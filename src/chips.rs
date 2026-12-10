//! Jobs on a MATS GPU node, read with its `chips` command over ssh. `host` is the ssh alias of
//! the home pod. chips runs jobs on Kubernetes, not Slurm, so its states are mapped to Slurm's
//! names and the rest of gpudash treats the jobs like any other.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};

use crate::remote::{self, Job, Log, Snapshot};
use crate::util::sh_quote;

// chips and kubectl live here; a non-login ssh shell may not have it on PATH. kubectl also needs
// the kubeconfig that chips finds for itself.
const PATH: &str = r#"export PATH="/opt/mats-system/bin:$PATH"
[ -z "${KUBECONFIG:-}" ] && [ -r /etc/mats/kubeconfig ] && export KUBECONFIG=/etc/mats/kubeconfig"#;

pub fn fetch(host: &str) -> Result<Snapshot, String> {
    let script = format!(
        r#"{PATH}
# a failed chips status must not look like an empty list (every job would "leave the queue")
if ! out=$(chips status --all 2>&1); then
  echo "@@FAIL|$(printf '%s\n' "$out" | tail -n 1)"
fi
printf '%s\n' "$out" | sed 's/^/@@S|/'
"#
    );
    parse_status(&remote::run(host, &script)?, Utc::now())
}

/// The "Your jobs" table of `chips status`. Its columns are padded to the widest cell, so each
/// value starts where its header does; NOTE is last and may hold spaces.
fn parse_status(out: &str, now: DateTime<Utc>) -> Result<Snapshot, String> {
    if let Some(e) = out.lines().find_map(|l| l.strip_prefix("@@FAIL|")) {
        return Err(if e.trim().is_empty() { "chips status failed".into() } else { e.trim().to_string() });
    }
    let lines: Vec<&str> = out.lines().filter_map(|l| l.strip_prefix("@@S|")).collect();
    let Some(at) = lines.iter().position(|l| l.starts_with("Your jobs")) else {
        return Err(lines.iter().map(|l| l.trim()).rfind(|l| !l.is_empty()).unwrap_or("no output from chips status").to_string());
    };
    let mut active = Vec::new();
    let mut done = Vec::new();
    let Some(header) = lines.get(at + 1).filter(|h| h.trim_start().starts_with("JOB")) else {
        return Ok(Snapshot { jobs: active, outputs: HashMap::new() });
    };
    let names = ["JOB", "TIER", "GPUS", "STATUS", "SUBMITTED", "ELAPSED", "NOTE"];
    let starts: Vec<usize> = names.iter().map(|n| header.find(n)).collect::<Option<_>>().ok_or("unexpected chips status table")?;
    for row in lines[at + 2..].iter().take_while(|l| !l.trim().is_empty()) {
        if row.trim_start().starts_with("...") {
            continue;
        }
        let cell = |i: usize| {
            let end = starts.get(i + 1).copied().unwrap_or(row.len()).min(row.len());
            row.get(starts[i].min(end)..end).unwrap_or("").trim()
        };
        let (name, tier, gpus, status, note) = (cell(0), cell(1), cell(2), cell(3), cell(6));
        let submitted = cell(4).strip_suffix(" ago").and_then(chips_secs);
        let elapsed = chips_secs(cell(5));
        let (state, exit) = match status {
            "Running" => ("RUNNING", ""),
            "Stopping" => ("COMPLETING", ""),
            "Succeeded" => ("COMPLETED", "0:0"),
            "Failed" if note.starts_with("hit its --time") => ("TIMEOUT", ""),
            "Failed" if note.starts_with("ran out of RAM") => ("OUT_OF_MEMORY", ""),
            "Failed" => ("FAILED", ""),
            // Queued, Waiting, Pending, Starting, Restarting
            _ => ("PENDING", ""),
        };
        let exit = match note.strip_prefix("exit code ") {
            Some(rest) => format!("{}:0", rest.split_whitespace().next().unwrap_or("?")),
            None => exit.to_string(),
        };
        let secs = |s: u64| Duration::seconds(s as i64);
        let ended = matches!(state, "COMPLETED" | "FAILED" | "TIMEOUT" | "OUT_OF_MEMORY");
        let job = Job {
            id: name.into(),
            name: short_name(name).into(),
            state: state.into(),
            used: elapsed,
            limit: None,
            gpu_label: match gpus { "0" => "cpu".into(), n => format!("{n}× GPU") },
            nodes: String::new(),
            start: (state == "RUNNING").then_some(elapsed).flatten().map(|e| now - secs(e)),
            // chips shows ages, not times: the end is about when it was submitted plus how long it ran
            end: if ended { Some(submitted.map_or(now, |s| now - secs(s) + secs(elapsed.unwrap_or(0)).min(secs(s)))) } else { None },
            workdir: String::new(),
            reason: if state == "PENDING" { format!("{status}: {note}").trim_end_matches([':', ' ']).to_string() } else { note.into() },
            partition: tier.into(),
            exit,
            gpus: Vec::new(),
            pod: None,
        };
        if ended { done.push(job) } else { active.push(job) }
    }
    active.sort_by_key(|j| !j.running());
    done.sort_by_key(|j| std::cmp::Reverse(j.end));
    active.extend(done);
    Ok(Snapshot { jobs: active, outputs: HashMap::new() })
}

/// chips run names jobs after the command plus "-MMDD-HHMMSS"; show the command part.
fn short_name(name: &str) -> &str {
    let b = name.as_bytes();
    let stamp = b.len() > 12 && b[b.len() - 12] == b'-' && b[b.len() - 7] == b'-'
        && b[b.len() - 11..b.len() - 7].iter().chain(&b[b.len() - 6..]).all(u8::is_ascii_digit);
    if stamp { &name[..name.len() - 12] } else { name }
}

/// '1d02h', '1h14m', '5m', '8s' -> seconds
fn chips_secs(s: &str) -> Option<u64> {
    let mut total = 0;
    let mut n = String::new();
    for c in s.trim().chars() {
        if c.is_ascii_digit() {
            n.push(c);
            continue;
        }
        let unit = match c { 'd' => 86400, 'h' => 3600, 'm' => 60, 's' => 1, _ => return None };
        total += n.parse::<u64>().ok()? * unit;
        n.clear();
    }
    n.is_empty().then_some(total).filter(|_| !s.trim().is_empty())
}

/// The job's output, from Kubernetes. stdout and stderr come mixed, as in `chips logs`.
pub fn fetch_log(host: &str, id: &str) -> Result<Option<Log>, String> {
    let script = format!(
        r#"{PATH}
job={id}
echo "@@PATH|$job"
if out=$(kubectl logs --tail=3000 --limit-bytes=2000000 "job/$job" 2>&1); then
  echo "@@SIZE|${{#out}}"
  printf '%s\n' "$out"
else
  echo "@@ERR|$(printf '%s\n' "$out" | tail -n 1)"
fi
"#,
        id = sh_quote(id)
    );
    remote::parse_log(&remote::run(host, &script)?)
}

pub fn cancel(host: &str, id: &str) -> Result<(), String> {
    let script = format!("{PATH}\nchips stop {} 2>&1 && echo @@OK || echo @@FAIL", sh_quote(id));
    let out = remote::run(host, &script)?;
    if out.contains("@@OK") {
        Ok(())
    } else {
        let msg = out.lines().filter(|l| !l.starts_with("@@")).map(str::trim).rfind(|l| !l.is_empty());
        Err(msg.unwrap_or("chips stop failed").to_string())
    }
}

/// The remote command for `s`: a shell in the running job's pod, or else in the home pod.
pub fn shell_command(running_id: Option<&str>) -> String {
    match running_id {
        Some(id) => format!("{PATH}; exec kubectl exec -it job/{} -- bash -l", sh_quote(id)),
        None => "cd /workspace 2>/dev/null; exec bash -l".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // copied from a real `chips status` (plus made-up rows for the other states)
    const STATUS: &str = "\
GPU quota for u-parallax
  dedicated   4/8 GPUs in use   never preempted by other fellows

Your GPU pods
  POD                         TIER    GPUS  STATUS   AGE    NOTE
  fibs-nla-1210-181022-nmnkf  queued  4     Running  1h14m

Your jobs (finished jobs are deleted after 24h)
  JOB                     TIER    GPUS  STATUS     SUBMITTED  ELAPSED  NOTE
  fibs-nla-1210-181022    queued  4     Running    1h14m ago  1h14m
  sweep-1210-190000       queued  1     Queued     2m ago     -        waiting in the queue (chips why sweep-1210-190000)
  nvidia-sm-1210-180800   queued  1     Failed     1h16m ago  5s       exit code 127
  big-1210-170000         queued  1     Failed     3h ago     1h00m    ran out of RAM (ask for more --mem)
  nvidia-smi-1210-165413  queued  1     Succeeded  2h30m ago  6s

Your storage: /workspace has 4009.3 of 4293 GB free.
";

    fn parse(s: &str) -> Result<Vec<Job>, String> {
        let out: String = s.lines().map(|l| format!("@@S|{l}\n")).collect();
        parse_status(&out, Utc::now()).map(|s| s.jobs)
    }

    #[test]
    fn reads_the_jobs_table() {
        let jobs = parse(STATUS).unwrap();
        let ids: Vec<&str> = jobs.iter().map(|j| j.id.as_str()).collect();
        // running first, then queued, then ended jobs newest first
        assert_eq!(ids, ["fibs-nla-1210-181022", "sweep-1210-190000", "nvidia-sm-1210-180800", "big-1210-170000", "nvidia-smi-1210-165413"]);
        let (run, queued, failed, oom, ok) = (&jobs[0], &jobs[1], &jobs[2], &jobs[3], &jobs[4]);
        assert!(run.running() && run.used == Some(74 * 60) && run.gpu_label == "4× GPU" && run.name == "fibs-nla");
        assert!(queued.pending() && queued.reason.contains("waiting in the queue") && queued.used.is_none());
        assert!(ok.finished() && ok.state == "COMPLETED" && ok.exit == "0:0");
        assert_eq!((failed.state.as_str(), failed.exit.as_str(), failed.used), ("FAILED", "127:0", Some(5)));
        assert_eq!(oom.state, "OUT_OF_MEMORY");
    }

    #[test]
    fn errors_and_empty_lists() {
        assert_eq!(parse("Your jobs (finished jobs are deleted after 24h)\n  none\n").unwrap().len(), 0);
        assert_eq!(parse("chips: command not found").unwrap_err(), "chips: command not found");
        let failed = "@@FAIL|error: You must be logged in to the server\n@@S|error: You must be logged in to the server\n";
        assert_eq!(parse_status(failed, Utc::now()).err().unwrap(), "error: You must be logged in to the server");
    }

    #[test]
    fn durations_and_names() {
        assert_eq!(chips_secs("1d02h"), Some(86400 + 7200));
        assert_eq!(chips_secs("1h14m"), Some(3600 + 840));
        assert_eq!(chips_secs("8s"), Some(8));
        assert_eq!(chips_secs("-"), None);
        assert_eq!(chips_secs("?"), None);
        assert_eq!(chips_secs(""), None);
        assert_eq!(short_name("fibs-nla-1210-181022"), "fibs-nla");
        assert_eq!(short_name("my-job"), "my-job");
    }
}
