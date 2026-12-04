use std::{future::pending, time::Duration};

use anyhow::{Context, Result};
use jiff::{Timestamp, Zoned};
use rig::{DynModel, operation::Completion};
use tokio::time::sleep;
use tracing::{info, warn};

use crate::{channels::oneshot::Oneshot, config::Job, session::Session};

pub async fn serve(
    jobs: Vec<Job>,
    model: DynModel<Completion>,
    context_size: u64,
    preamble: String,
) -> Result<()> {
    if jobs.is_empty() {
        // never return, as a task ending would take the daemon down (see `main`)
        return pending::<Result<()>>().await;
    }

    // inclusive, so a fire time exactly at startup is still due
    let now = Zoned::now();
    let mut next_fire: Vec<Zoned> = jobs
        .iter()
        .map(|job| {
            job.cron.find_next_occurrence(&now, true).with_context(|| {
                format!(
                    "job '{}' never fires with expression '{}'",
                    job.name, job.cron
                )
            })
        })
        .collect::<Result<_>>()?;
    let schedule = jobs
        .iter()
        .zip(&next_fire)
        .map(|(job, fire)| format!("{} {}", job.name, fire.datetime()))
        .collect::<Vec<_>>()
        .join(", ");
    info!("scheduled {schedule}");

    loop {
        let (index, fire) = next_fire
            .iter()
            .enumerate()
            .min_by_key(|(_, fire)| *fire)
            .expect("there is at least one job");
        let fire = fire.clone();
        let wait = Duration::try_from(fire.timestamp() - Timestamp::now()).unwrap_or_default();
        sleep(wait).await;

        let job = &jobs[index];
        run(job, &model, context_size, &preamble).await;
        // exclusive, as inclusive would return the fired time right back and spin
        next_fire[index] = job
            .cron
            .find_next_occurrence(&fire, false)
            .with_context(|| format!("job '{}' stopped firing", job.name))?;
    }
}

#[tracing::instrument(name = "job run", skip_all, fields(job = %job.name))]
async fn run(job: &Job, model: &DynModel<Completion>, context_size: u64, preamble: &str) {
    info!("starting");
    let outcome = async {
        Session::builder(
            Oneshot::new(job.prompt.clone()),
            preamble,
            model.clone(),
            context_size,
            job.tools.clone(),
            job.allowed_hosts.clone(),
        )
        .named(&job.name)?
        .serve()
        .await
    }
    .await;
    match outcome {
        Ok(_) => info!("finished"),
        Err(err) => warn!("failed ({err:#})"),
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use croner::Cron;
    use rig::test_utils::{MockCompletionModel, MockStreamEvent};

    use super::*;
    use crate::tools::EgressPolicy;

    fn job(cron: &str) -> Job {
        Job {
            name: "j".into(),
            cron: Cron::from_str(cron).unwrap(),
            prompt: String::new(),
            tools: Vec::new(),
            allowed_hosts: EgressPolicy::default(),
        }
    }

    #[tokio::test]
    async fn a_cron_that_never_fires_stops_the_scheduler() {
        // every February 30th — parsable, but there is no next fire time
        let model =
            MockCompletionModel::from_stream_turns(Vec::<Vec<MockStreamEvent>>::new()).erase();
        let err = serve(vec![job("0 0 0 30 2 *")], model, 10_000, String::new())
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("never fires"), "{message}");
        assert!(message.contains("30"), "{message}");
    }

    #[test]
    fn unix_and_second_prefixed_expressions_are_understood() {
        for expression in ["*/5 * * * *", "30 9 * * MON-FRI", "0 */10 * * * *"] {
            let cron = Cron::from_str(expression).unwrap();
            assert!(
                cron.find_next_occurrence(&Zoned::now(), false).is_ok(),
                "{expression}"
            );
        }
    }
}
