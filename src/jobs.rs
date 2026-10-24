use std::{future::pending, time::Duration};

use anyhow::{Context, Result};
use jiff::{Timestamp, Zoned};
use rig::{DynModel, operation::Completion};
use tokio::time::sleep;
use tracing::{info, warn};

use johnnie::{session_path, workspace_path};

use crate::{channels::oneshot::Oneshot, config::Job, session::Session};

/// Report filename stamp; milliseconds keep replayed runs distinct.
const REPORT_STAMP: &str = "%Y-%m-%dT%H:%M:%S%.3f";

/// Runs the config's jobs sequentially by fire time, replaying the fire times
/// due during a run instead of skipping them. A never-firing expression is
/// fatal at startup; a failing run is only logged. Never returns.
pub async fn serve(
    jobs: Vec<Job>,
    model: DynModel<Completion>,
    context_size: u64,
    preamble: String,
) -> Result<()> {
    if jobs.is_empty() {
        // stay alive like the other channels: a returning task would take the daemon down
        return pending::<Result<()>>().await;
    }

    // inclusive: a fire time exactly at startup is still due
    let mut next_fire: Vec<Zoned> = jobs
        .iter()
        .map(|job| {
            job.cron
                .find_next_occurrence(&Zoned::now(), true)
                .with_context(|| {
                    format!(
                        "job '{}' never fires with expression '{}'",
                        job.name, job.cron
                    )
                })
        })
        .collect::<Result<_>>()?;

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
        if let Err(err) = run(job, &model, context_size, &preamble).await {
            warn!("job {} failed ({err:#})", job.name);
        }
        // exclusive: inclusive would return the fired time right back and spin
        next_fire[index] = job
            .cron
            .find_next_occurrence(&fire, false)
            .with_context(|| format!("job '{}' stopped firing", job.name))?;
    }
}

/// One job run: a fresh headless session over `Oneshot` in the job's own
/// workspace, its report saved beside it in the job dir's `runs/`.
/// The `job run` span names the job, so its logs below never repeat it.
#[tracing::instrument(name = "job run", skip_all, fields(job = %job.name))]
async fn run(
    job: &Job,
    model: &DynModel<Completion>,
    context_size: u64,
    preamble: &str,
) -> Result<()> {
    info!("starting");
    let session = Session::new(
        Oneshot::new(job.prompt.clone()),
        preamble,
        model.clone(),
        context_size,
        Some(workspace_path(&job.name)?),
        job.tools.clone(),
        0,
    )?;
    let channel = session.serve().await?;

    let report = channel.report.trim();
    if report.is_empty() {
        warn!("ended without a report: nothing saved");
        return Ok(());
    }
    // outside the sandbox's writable workspace, so a run cannot rewrite its history
    let runs = session_path(&job.name)?.join("runs");
    tokio::fs::create_dir_all(&runs)
        .await
        .with_context(|| format!("failed to create {}", runs.display()))?;
    let stamp = Zoned::now().strftime(REPORT_STAMP).to_string();
    let path = runs.join(format!("{stamp}.md"));
    tokio::fs::write(&path, format!("{report}\n"))
        .await
        .with_context(|| format!("failed to save the report to {}", path.display()))?;
    info!("report saved to {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use croner::Cron;
    use rig::test_utils::{MockCompletionModel, MockStreamEvent};

    use super::*;

    fn job(cron: &str) -> Job {
        Job {
            name: "j".into(),
            cron: Cron::from_str(cron).unwrap(),
            prompt: String::new(),
            tools: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_cron_that_never_fires_stops_the_scheduler() {
        // every February 30th: parsable, but there is no next fire time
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

    #[test]
    fn a_report_stamp_is_a_safe_filename() {
        let stamp = Zoned::now().strftime(REPORT_STAMP).to_string();
        assert!(
            stamp.len() == 23
                && stamp
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'T' | b':' | b'.')),
            "{stamp}"
        );
    }
}
