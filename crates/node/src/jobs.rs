//! Jobs from the hub, as the scheduler runs them.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::sync::Arc;
use std::time::Duration;
use watcher_core::{ConfigThreshold, FlapThresholds, Format, ThresholdSpec};
use watcher_exec::builtin::proxmox;
use watcher_exec::scheduler::Job;
use watcher_exec::ssh::{Remote, Target};
use watcher_exec::{Builtin, CommandLine, DEFAULT_OUTPUT_LIMIT, ExecOptions};
use watcher_proto as proto;
use watcher_proto::job::Command;

/// The jobs of `config`, with programs looked up in `path`.
///
/// Every job is kept: one this version doesn't understand (from a newer
/// hub) gets a command that fails with the reason, so its service shows
/// UNKNOWN rather than never getting a result.
pub fn jobs(config: proto::Config, path: &Arc<OsStr>) -> Vec<Job> {
    config.jobs.into_iter().map(|j| job(j, path)).collect()
}

pub(crate) fn job(job: proto::Job, path: &Arc<OsStr>) -> Job {
    // Problems of any part end up in the command.
    let mut problem = None;
    let mut keep = |r: Result<(), String>| {
        if let Err(why) = r {
            problem.get_or_insert(why);
        }
    };

    let format = match job.format() {
        // Also what an unknown number reads as, so check the number.
        proto::Format::Auto => {
            if job.format != proto::Format::Auto as i32 {
                keep(Err("its output format".into()));
            }
            Format::Auto
        }
        proto::Format::Nagios => Format::Nagios,
        proto::Format::KeyValue => Format::KeyValue,
        proto::Format::Json => Format::Json,
    };
    let mut thresholds = BTreeMap::new();
    for (metric, t) in &job.thresholds {
        match threshold(t) {
            Ok(spec) => {
                thresholds.insert(metric.clone(), spec);
            }
            Err(why) => keep(Err(format!("the thresholds of {metric}: {why}"))),
        }
    }
    let remote = job.remote.map(|r| Remote {
        target: Target {
            address: r.address,
            port: port(r.port),
            user: r.user,
            secret: r.secret,
        },
        copy: r.copy,
    });
    let command = match job.command {
        Some(Command::Argv(argv)) => Some(CommandLine::Argv(argv.args)),
        Some(Command::Shell(script)) => Some(CommandLine::Shell(script)),
        Some(Command::Builtin(b)) => match builtin(b) {
            Ok(b) => Some(CommandLine::Builtin(b)),
            Err(why) => {
                keep(Err(why));
                None
            }
        },
        None => {
            keep(Err("its kind of command".into()));
            None
        }
    };
    let (command, remote) = match problem {
        Some(why) => {
            let why = format!("this node's Watcher version can't run this check: {why}");
            (Some(CommandLine::Unsupported(why)), None)
        }
        None => (command, remote),
    };
    Job {
        id: job.id,
        command,
        remote,
        options: ExecOptions {
            timeout: Duration::from_millis(job.timeout_ms),
            output_limit: DEFAULT_OUTPUT_LIMIT,
            path: Some(path.clone()),
        },
        format,
        thresholds,
        interval: Duration::from_millis(job.interval_ms),
        retry_interval: Duration::from_millis(job.retry_interval_ms),
        max_attempts: job.max_attempts,
        host_check: job.host_check,
        // Only for passive services, which stay on the hub.
        freshness: None,
        flap: job.flap.map(|f| FlapThresholds {
            low: f.low,
            high: f.high,
        }),
    }
}

fn threshold(t: &proto::Thresholds) -> Result<ThresholdSpec, String> {
    let parse = |text: &Option<String>| {
        text.as_deref()
            .map(ConfigThreshold::parse)
            .transpose()
            .map_err(|e| e.to_string())
    };
    Ok(ThresholdSpec {
        warn: parse(&t.warn)?,
        crit: parse(&t.crit)?,
    })
}

fn builtin(b: proto::Builtin) -> Result<Builtin, String> {
    let settings = b.proxmox.map(|p| proxmox::Settings {
        secret: p.secret,
        port: port(p.port),
        fingerprint: p.fingerprint,
        verify: p.verify,
        vmid: p.vmid,
    });
    Builtin::with_proxmox(&b.name, &b.address, &b.vars, settings.as_ref())
}

/// The API that discovery asks.
pub(crate) fn connection(find: proto::FindGuests) -> Result<proxmox::Connection, String> {
    let p = find.proxmox.ok_or("the hub sent no Proxmox VE settings")?;
    let fingerprint = p.fingerprint.as_deref();
    proxmox::Connection::new(
        &find.address,
        port(p.port),
        &p.secret,
        fingerprint,
        p.verify,
    )
}

/// Ports are `uint32` on the wire, since protobuf has nothing smaller; the
/// hub only sends valid ones.
fn port(port: u32) -> u16 {
    u16::try_from(port).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(job: proto::Job) -> Job {
        let config = proto::Config {
            jobs: vec![job],
            ..Default::default()
        };
        jobs(config, &Arc::from(OsStr::new("/bin"))).remove(0)
    }

    fn unsupported(job: proto::Job) -> String {
        match run(job).command {
            Some(CommandLine::Unsupported(why)) => why,
            other => panic!("{other:?}"),
        }
    }

    /// Jobs a newer hub might send must not go silent.
    #[test]
    fn unknown_parts_become_a_failing_command() {
        let argv = Command::Argv(proto::Argv {
            args: vec!["true".into()],
        });
        let job = proto::Job {
            id: "h/s".into(),
            command: Some(argv),
            ..Default::default()
        };
        assert_eq!(
            run(job.clone()).command,
            Some(CommandLine::Argv(vec!["true".into()]))
        );

        let why = unsupported(proto::Job {
            command: None,
            ..job.clone()
        });
        assert!(why.contains("kind of command"), "{why}");
        let why = unsupported(proto::Job {
            format: 99,
            ..job.clone()
        });
        assert!(why.contains("output format"), "{why}");
        let smtp = Command::Builtin(proto::Builtin {
            name: "smtp".into(),
            ..Default::default()
        });
        let why = unsupported(proto::Job {
            command: Some(smtp),
            ..job
        });
        assert!(why.contains("smtp"), "{why}");
    }
}
