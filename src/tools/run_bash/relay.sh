#!/usr/bin/env bash
host=$1 port=$2 socket=$3 probe_host=$4 ready_marker=$5 half_close_timeout=$6 command=$7
readonly probe_read_timeout=0.2

socat -t "$half_close_timeout" "TCP4-LISTEN:$port,bind=$host,reuseaddr,fork" "UNIX-CONNECT:$socket" >/dev/null &
relay=$!

proxy_ready() {
    local status header
    printf 'OPTIONS * HTTP/1.1\r\nHost: %s\r\n\r\n' "$probe_host" >&3 || return 1
    IFS= read -r -t "$probe_read_timeout" status <&3 || return 1
    [[ $status == 'HTTP/1.1 204 '*$'\r' || $status == $'HTTP/1.1 204\r' ]] || return 1
    while IFS= read -r -t "$probe_read_timeout" header <&3; do
        [[ $header == $'\r' ]] && return 0
        [[ $header == *$'\r' ]] || return 1
    done
    return 1
}

for ((attempt = 0; attempt < 20; attempt++)); do
    kill -0 "$relay" 2>/dev/null || break
    if { proxy_ready 3<>"/dev/tcp/$host/$port"; } 2>/dev/null; then
        proxy="http://$host:$port"
        export http_proxy="$proxy" https_proxy="$proxy" HTTP_PROXY="$proxy" HTTPS_PROXY="$proxy"
        printf '%s' "$ready_marker"
        exec bash -c -- "$command"
    fi
    sleep 0.05
done

kill "$relay" 2>/dev/null
wait "$relay" 2>/dev/null
printf 'run_bash: no readiness response from the proxy through the relay at %s:%s\n' "$host" "$port" >&2
exit 1
