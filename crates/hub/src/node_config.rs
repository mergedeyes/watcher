//! What a node gets of the configuration: the checks of its hosts, as jobs
//! it can run without the object files.

use crate::ssh::remote;
use std::time::Duration;
use watcher_config::{Config, Host, Service, proxmox_target};
use watcher_core::Format;
use watcher_exec::builtin::proxmox;
use watcher_exec::{Builtin, CommandLine};
use watcher_proto as proto;
use watcher_proto::job::Command;

/// The node that runs `service`, if it isn't the hub itself. Passive
/// services have nothing to run: their results are submitted to the hub,
/// which also needs no link to the node to take them.
pub(crate) fn node_of<'a>(config: &'a Config, service: &Service) -> Option<&'a str> {
    let node = config.host(service).node.as_deref();
    node.filter(|_| service.command.is_some())
}

/// The checks that run on `node`, without their states.
pub fn node_config(config: &Config, node: &str) -> proto::Config {
    let jobs = config
        .services
        .iter()
        .filter(|s| node_of(config, s) == Some(node))
        .map(|s| job(config, s))
        .collect();
    proto::Config {
        jobs,
        states: Vec::new(),
    }
}

pub(crate) fn job(config: &Config, service: &Service) -> proto::Job {
    let settings = &service.settings;
    let command = service.command.as_ref().and_then(|command| match command {
        CommandLine::Argv(args) => Some(Command::Argv(proto::Argv { args: args.clone() })),
        CommandLine::Shell(script) => Some(Command::Shell(script.clone())),
        CommandLine::Builtin(b) => Some(Command::Builtin(builtin(config, service, b))),
        // Never in a configuration; the node reports a missing command.
        CommandLine::Unsupported(_) => None,
    });
    proto::Job {
        id: service.id.clone(),
        command,
        remote: remote(config, service).map(|r| proto::Remote {
            address: r.target.address,
            port: r.target.port.into(),
            user: r.target.user,
            secret: r.target.secret,
            copy: r.copy,
        }),
        timeout_ms: ms(settings.timeout),
        format: match settings.format {
            Format::Auto => proto::Format::Auto,
            Format::Nagios => proto::Format::Nagios,
            Format::KeyValue => proto::Format::KeyValue,
            Format::Json => proto::Format::Json,
        }
        .into(),
        thresholds: settings
            .thresholds
            .iter()
            .map(|(metric, t)| {
                let thresholds = proto::Thresholds {
                    warn: t.warn.as_ref().map(ToString::to_string),
                    crit: t.crit.as_ref().map(ToString::to_string),
                };
                (metric.clone(), thresholds)
            })
            .collect(),
        interval_ms: ms(settings.interval),
        retry_interval_ms: ms(settings.retry_interval),
        max_attempts: settings.max_attempts,
        host_check: config.is_host_check(service),
        flap: settings.flap.map(|f| proto::Flap {
            low: f.low,
            high: f.high,
        }),
    }
}

/// The settings the configuration built `check` from. A service's vars are
/// the ones its built-in check was made with, macros expanded.
fn builtin(config: &Config, service: &Service, check: &Builtin) -> proto::Builtin {
    let host = config.host(service);
    let name = check.name();
    let proxmox = proxmox::NAMES
        .contains(&name)
        .then(|| proxmox_api(config, host))
        .flatten();
    let (address, proxmox) = match proxmox {
        Some((api, settings)) => (api, Some(settings)),
        None => (host.address.clone(), None),
    };
    proto::Builtin {
        name: name.into(),
        address,
        vars: service.vars.clone(),
        proxmox,
    }
}

/// The Proxmox VE API of `host`: its address and how to log in.
pub(crate) fn proxmox_api(config: &Config, host: &Host) -> Option<(String, proto::Proxmox)> {
    let (address, s) = proxmox_target(config, host)?;
    let settings = proto::Proxmox {
        secret: s.secret,
        port: s.port.into(),
        fingerprint: s.fingerprint,
        verify: s.verify,
        vmid: s.vmid,
    };
    Some((address, settings))
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}
