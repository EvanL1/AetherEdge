//! Manage AetherEdge services with Docker Compose or systemd.

use anyhow::Result;
use clap::Subcommand;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Subcommand)]
pub enum ServiceCommands {
    #[command(about = "Start one or more AetherEdge services")]
    Start {
        /// Service names (optional, starts all if not specified)
        services: Vec<String>,
    },

    #[command(about = "Stop one or more AetherEdge services")]
    Stop {
        /// Service names (optional, stops all if not specified)
        services: Vec<String>,
    },

    #[command(about = "Restart one or more AetherEdge services")]
    Restart {
        /// Service names (optional, restarts all if not specified)
        services: Vec<String>,
    },

    #[command(about = "Display status of AetherEdge services")]
    Status {
        /// Service names (optional, shows all if not specified)
        services: Vec<String>,
    },

    #[command(about = "View logs for AetherEdge services")]
    Logs {
        /// Service name
        service: String,
        /// Follow log output
        #[arg(short, long)]
        follow: bool,
        /// Number of lines to show from the end
        #[arg(short = 'n', long, default_value = "100")]
        tail: String,
    },

    #[command(about = "Build Docker images for services")]
    Build {
        /// Service names (optional, builds all if not specified)
        services: Vec<String>,
    },

    #[command(about = "Pull latest Docker images")]
    Pull,

    #[command(about = "Clean up Docker volumes and networks")]
    Clean {
        /// Also remove volumes (long form only; -v is the global verbose flag)
        #[arg(long)]
        volumes: bool,
    },

    #[command(about = "Force recreate containers with latest images")]
    Refresh {
        /// Service names (optional, refreshes all if not specified)
        services: Vec<String>,
        /// Also pull latest images before recreating
        #[arg(short, long)]
        pull: bool,
        /// Use smart mode (only recreate changed images; extensions stay explicit)
        #[arg(short, long)]
        smart: bool,
    },
}

pub async fn handle_command(
    cmd: ServiceCommands,
    mode: crate::deploy_mode::DeployMode,
) -> Result<()> {
    use crate::deploy_mode::DeployMode::{Docker, Systemd};
    use ServiceCommands::*;

    match cmd {
        Start { services } => {
            match mode {
                Docker => {
                    ensure_logs_dir_exists()?;
                    execute_docker_compose(&build_docker_compose_args("up", "-d", services))?;
                },
                Systemd => execute_systemctl(&build_systemctl_args("start", &services))?,
            }
            println!("Services started");
        },
        Stop { services } => {
            match mode {
                Docker => execute_docker_compose(&build_docker_compose_args("stop", "", services))?,
                Systemd => execute_systemctl(&build_systemctl_args("stop", &services))?,
            }
            println!("Services stopped");
        },
        Restart { services } => {
            match mode {
                Docker => {
                    ensure_logs_dir_exists()?;
                    if services.iter().all(|s| s.eq_ignore_ascii_case("all")) {
                        // IO writes SHM. Restart it before automation and the other readers.
                        execute_docker_compose(&["restart", "aether-io"])?;
                        execute_docker_compose(&["restart", "aether-automation"])?;
                        execute_docker_compose(&[
                            "restart",
                            "aether-api",
                            "aether-history",
                            "aether-alarm",
                            "aether-uplink",
                        ])?;
                    } else {
                        execute_docker_compose(&build_docker_compose_args(
                            "restart", "", services,
                        ))?;
                    }
                },
                Systemd => execute_systemctl(&build_systemctl_args("restart", &services))?,
            }
            println!("Services restarted");
        },
        Status { services } => match mode {
            Docker => execute_docker_compose(&build_docker_compose_args("ps", "", services))?,
            Systemd => execute_systemctl(&build_systemctl_args("status", &services))?,
        },
        Logs {
            service,
            follow,
            tail,
        } => match mode {
            Docker => {
                let target = compose_service_target(&service);
                let mut args = vec!["logs"];
                if follow {
                    args.push("-f");
                }
                args.extend(["--tail", &tail, &target]);
                execute_docker_compose(&args)?;
            },
            Systemd => {
                let mut cmd = Command::new("journalctl");
                cmd.args(["-u", &service]);
                if follow {
                    cmd.arg("-f");
                }
                if tail != "all" {
                    cmd.args(["-n", &tail]);
                }
                if !cmd.status()?.success() {
                    anyhow::bail!("journalctl failed for {service}");
                }
            },
        },
        Refresh {
            services,
            pull,
            smart,
        } => match mode {
            Systemd => {
                if smart {
                    eprintln!(
                        "note: --smart has no effect in systemd mode; performing a plain restart"
                    );
                }
                execute_systemctl(&build_systemctl_args("restart", &services))?;
            },
            Docker => {
                ensure_logs_dir_exists()?;
                let targets = refresh_targets(&services);
                if smart {
                    smart_refresh(&targets, pull)?;
                } else {
                    force_refresh_services(&targets, pull, execute_docker_compose)?;
                    println!("Services refreshed successfully");
                }
            },
        },
        Build { .. } | Pull | Clean { .. } if mode == Systemd => {
            anyhow::bail!(
                "Container image management is unavailable in systemd mode. Re-run the .run installer to upgrade binaries."
            );
        },
        Build { services } => {
            execute_docker_compose(&build_docker_compose_args("build", "", services))?;
            println!("Images built");
        },
        Pull => {
            execute_docker_compose(&["pull"])?;
            println!("Images pulled");
        },
        Clean { volumes: true } => {
            execute_docker_compose(&["down", "-v"])?;
            println!("Services stopped and volumes removed");
        },
        Clean { volumes: false } => {
            execute_docker_compose(&["down"])?;
            println!("Services stopped");
        },
    }
    Ok(())
}

fn smart_refresh(targets: &[String], pull: bool) -> Result<()> {
    use std::io::{Write, stdin, stdout};

    let mut changed = prepare_smart_refresh(
        targets,
        pull,
        execute_docker_compose,
        check_container_image_changed,
    )?;
    if service_is_targeted(&changed, "timescaledb") {
        print!("PostgreSQL history extension image changed. Recreate it? (yes/NO) ");
        stdout().flush()?;
        let mut input = String::new();
        stdin().read_line(&mut input)?;
        if input.trim() != "yes" {
            changed.retain(|name| name != "timescaledb");
            println!("Skipped PostgreSQL history extension recreation");
        }
    }
    // An empty Compose target list means all services, so never pass it through.
    if !changed.is_empty() {
        force_refresh_services(&changed, false, execute_docker_compose)?;
        println!("Recreated {}", changed.join(", "));
    } else {
        println!("No containers recreated");
    }
    Ok(())
}

/// Ensure the Compose log target is a real directory without rewriting an
/// operator-owned symlink when external media is unavailable.
fn ensure_logs_dir_exists() -> Result<()> {
    let logs_path = std::env::var("AETHER_LOG_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("logs"));
    ensure_logs_path_exists(&logs_path)
}

fn ensure_logs_path_exists(logs_path: &Path) -> Result<()> {
    match fs::symlink_metadata(logs_path) {
        Ok(metadata) if metadata.file_type().is_symlink() => anyhow::bail!(
            "refusing symlinked Docker log path {}; restore its target or choose AETHER_LOG_PATH explicitly",
            logs_path.display()
        ),
        Ok(metadata) if !metadata.is_dir() => anyhow::bail!(
            "Docker log path is not a directory: {}",
            logs_path.display()
        ),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            println!("Creating logs directory: {}", logs_path.display());
            fs::create_dir_all(logs_path).map_err(Into::into)
        },
        Err(error) => Err(error.into()),
    }
}

fn build_docker_compose_args(command: &str, flag: &str, services: Vec<String>) -> Vec<String> {
    let mut args = vec![command.to_string()];
    if !flag.is_empty() {
        args.push(flag.to_string());
    }

    args.extend(refresh_targets(&services));
    args
}

fn compose_service_target(service: &str) -> String {
    if service.eq_ignore_ascii_case("aether-timescaledb") {
        "timescaledb".to_owned()
    } else {
        service.to_owned()
    }
}

fn service_is_targeted(target_services: &[String], name: &str) -> bool {
    target_services
        .iter()
        .any(|service| service.eq_ignore_ascii_case(name))
}

const CORE_DOCKER_SERVICES: &[&str] = &[
    "aether-io",
    "aether-automation",
    "aether-history",
    "aether-api",
    "aether-uplink",
    "aether-alarm",
];

fn refresh_targets(services: &[String]) -> Vec<String> {
    services
        .iter()
        .filter(|service| !service.eq_ignore_ascii_case("all"))
        .map(|service| compose_service_target(service))
        .collect()
}

fn docker_pull_args(target_services: &[String]) -> Vec<String> {
    let mut args = vec!["pull".to_string()];
    args.extend(target_services.iter().cloned());
    args
}

/// A failed pull must return before inspecting or replacing any containers.
fn prepare_smart_refresh<Execute, ImageChanged>(
    target_services: &[String],
    pull: bool,
    mut execute: Execute,
    mut image_changed: ImageChanged,
) -> Result<Vec<String>>
where
    Execute: FnMut(&[String]) -> Result<()>,
    ImageChanged: FnMut(&str) -> Result<bool>,
{
    // A shared tag can refer to different running images after a partial upgrade.
    let mut selected = Vec::new();
    for &service in CORE_DOCKER_SERVICES {
        if target_services.is_empty() || service_is_targeted(target_services, service) {
            selected.push(service.to_owned());
        }
    }
    if service_is_targeted(target_services, "timescaledb") {
        selected.push("timescaledb".into());
    }
    if pull && !selected.is_empty() {
        execute(&docker_pull_args(&selected))?;
    }

    let mut changed = Vec::new();
    for service in selected {
        let container = if service == "timescaledb" {
            "aether-timescaledb"
        } else {
            &service
        };
        if image_changed(container)? {
            changed.push(service);
        }
    }
    Ok(changed)
}

/// Replace in place without stopping containers before a successful pull.
fn force_refresh_services<Execute>(
    target_services: &[String],
    pull: bool,
    mut execute: Execute,
) -> Result<()>
where
    Execute: FnMut(&[String]) -> Result<()>,
{
    if pull {
        execute(&docker_pull_args(target_services))?;
    }

    let mut up_args = vec![
        "up".to_string(),
        "-d".to_string(),
        "--force-recreate".to_string(),
    ];
    up_args.extend(target_services.iter().cloned());
    execute(&up_args)
}

/// Maps a systemctl verb + service-name list to unit-file arguments.
/// Empty `services` means "the whole stack" (`aether.target`), matching
/// `build_docker_compose_args`'s existing "empty = all services" convention.
fn build_systemctl_args(verb: &str, services: &[String]) -> Vec<String> {
    let mut args = vec![verb.to_string()];
    if services.is_empty() {
        args.push("aether.target".to_string());
    } else {
        args.extend(services.iter().cloned());
    }
    args
}

fn execute_systemctl(args: &[String]) -> Result<()> {
    let output = Command::new("systemctl").args(args).output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("systemctl {} failed: {}", args.join(" "), stderr.trim());
    }
    Ok(())
}

fn execute_docker_compose(args: &[impl AsRef<std::ffi::OsStr>]) -> Result<()> {
    let compose_file = if std::path::Path::new("/opt/AetherEdge/docker-compose.yml").exists() {
        "/opt/AetherEdge/docker-compose.yml"
    } else if std::path::Path::new("docker-compose.yml").exists() {
        "docker-compose.yml"
    } else {
        return Err(anyhow::anyhow!(
            "docker-compose.yml not found in /opt/AetherEdge or current directory"
        ));
    };

    // Detect which Docker Compose version is available
    let use_v2 = Command::new("docker")
        .args(["compose", "version"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    let mut command = if use_v2 {
        let mut docker = Command::new("docker");
        docker.arg("compose");
        docker
    } else {
        Command::new("docker-compose")
    };
    // Inherit the terminal so logs --follow streams without buffering.
    let status = command.args(["-f", compose_file]).args(args).status()?;
    if !status.success() {
        anyhow::bail!("Docker compose command failed: {status}");
    }
    Ok(())
}

/// Check if a container's image has changed compared to the local image
fn check_container_image_changed(container_name: &str) -> Result<bool> {
    let running_image_output = Command::new("docker")
        .args(["inspect", container_name, "--format={{.Image}}"])
        .output();

    let running_image_id = match running_image_output {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).into_owned()
        },
        _ => {
            return Ok(true); // Container doesn't exist, assume needs update
        },
    };

    let image_name = if container_name == "aether-timescaledb" {
        "timescale/timescaledb:2.25.2-pg17"
    } else if CORE_DOCKER_SERVICES.contains(&container_name) {
        "aetherems:latest"
    } else {
        return Ok(false);
    };

    let local_image_output = Command::new("docker")
        .args(["image", "inspect", "--format={{.Id}}", image_name])
        .output()?;

    if !local_image_output.status.success() {
        return Ok(true); // Image not found locally, assume needs update
    }

    let local_image_id = String::from_utf8_lossy(&local_image_output.stdout).into_owned();

    Ok(!image_ids_match(&running_image_id, &local_image_id))
}

fn normalize_image_id(raw_image_id: &str) -> Option<String> {
    let image_id = raw_image_id
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?
        .to_ascii_lowercase();
    let digest = image_id.strip_prefix("sha256:").unwrap_or(&image_id);

    (!digest.is_empty()).then(|| digest.to_string())
}

fn image_ids_match(running_image_id: &str, local_image_id: &str) -> bool {
    match (
        normalize_image_id(running_image_id),
        normalize_image_id(local_image_id),
    ) {
        (Some(running), Some(local)) => running == local,
        _ => false,
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // Test code - unwrap is acceptable
mod tests {
    use super::*;
    use clap::Parser;
    use std::cell::RefCell;

    #[derive(clap::Parser)]
    struct ServiceCli {
        #[command(subcommand)]
        command: ServiceCommands,
    }

    #[test]
    fn generic_services_reload_alias_is_absent_from_the_cli() {
        assert!(
            ServiceCli::try_parse_from(["services", "reload", "aether-io"]).is_err(),
            "configuration convergence must use governed application commands or a supervised restart"
        );
    }

    #[test]
    fn docker_image_ids_are_compared_in_one_canonical_form() {
        assert!(image_ids_match(
            " sha256:ABCDEF0123456789\n",
            "abcdef0123456789"
        ));
        assert!(!image_ids_match(
            "sha256:abcdef0123456789",
            "sha256:0123456789abcdef"
        ));
        assert!(!image_ids_match("\n", "sha256:abcdef0123456789"));
    }

    #[test]
    fn smart_refresh_checks_each_selected_container() -> Result<()> {
        let mut inspected = Vec::new();
        let changes = prepare_smart_refresh(
            &["aether-io".into(), "aether-api".into()],
            false,
            |_| anyhow::bail!("unexpected pull"),
            |name| {
                inspected.push(name.to_owned());
                Ok(name == "aether-api")
            },
        )?;
        assert_eq!(inspected, ["aether-io", "aether-api"]);
        assert_eq!(changes, ["aether-api"]);
        Ok(())
    }

    #[test]
    fn smart_refresh_with_no_targets_probes_only_core_services() -> Result<()> {
        let mut inspected = Vec::new();
        let changed = prepare_smart_refresh(
            &[],
            false,
            |_| anyhow::bail!("unexpected pull"),
            |name| {
                inspected.push(name.to_owned());
                Ok(false)
            },
        )?;
        assert_eq!(inspected, CORE_DOCKER_SERVICES);
        assert!(changed.is_empty());
        Ok(())
    }

    #[test]
    fn smart_refresh_pulls_before_detecting_image_changes() {
        let events = RefCell::new(Vec::new());
        let changes = prepare_smart_refresh(
            &["aether-io".to_string()],
            true,
            |args| {
                events
                    .borrow_mut()
                    .push(format!("compose:{}", args.join(" ")));
                Ok(())
            },
            |container| {
                events.borrow_mut().push(format!("inspect:{container}"));
                Ok(true)
            },
        )
        .unwrap();

        assert_eq!(changes, ["aether-io"]);
        assert_eq!(
            events.into_inner(),
            vec!["compose:pull aether-io", "inspect:aether-io"]
        );
    }

    #[test]
    fn smart_refresh_pull_failure_skips_image_detection() {
        let inspected_containers = RefCell::new(Vec::new());
        let result = prepare_smart_refresh(
            &["aether-io".to_string()],
            true,
            |_args| anyhow::bail!("registry unavailable"),
            |container| {
                inspected_containers
                    .borrow_mut()
                    .push(container.to_string());
                Ok(true)
            },
        );

        assert!(result.is_err());
        assert!(inspected_containers.into_inner().is_empty());
    }

    #[test]
    fn force_refresh_pulls_before_non_destructive_recreation() {
        let mut commands = Vec::new();
        force_refresh_services(&["aether-io".to_string()], true, |args| {
            commands.push(args.to_vec());
            Ok(())
        })
        .unwrap();

        assert_eq!(
            commands,
            vec![
                vec!["pull", "aether-io"],
                vec!["up", "-d", "--force-recreate", "aether-io"],
            ]
        );
        assert!(
            commands
                .iter()
                .flatten()
                .all(|arg| !matches!(arg.as_str(), "down" | "stop" | "rm"))
        );
    }

    #[test]
    fn force_refresh_pull_failure_leaves_running_containers_untouched() {
        let mut commands = Vec::new();
        let result = force_refresh_services(&["aether-io".to_string()], true, |args| {
            commands.push(args.to_vec());
            anyhow::bail!("registry unavailable")
        });

        assert!(result.is_err());
        assert_eq!(commands, vec![vec!["pull", "aether-io"]]);
    }

    #[test]
    fn log_path_creation_is_nondestructive() {
        let directory = tempfile::tempdir().expect("create log-path fixture");
        let missing = directory.path().join("new-logs");
        ensure_logs_path_exists(&missing).expect("create missing log directory");
        assert!(missing.is_dir());

        let regular_file = directory.path().join("not-a-directory");
        fs::write(&regular_file, "operator data").expect("write log-path fixture");
        assert!(ensure_logs_path_exists(&regular_file).is_err());
        assert_eq!(
            fs::read_to_string(&regular_file).expect("read preserved fixture"),
            "operator data"
        );
    }

    #[cfg(unix)]
    #[test]
    fn log_path_symlinks_are_rejected_without_replacement() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().expect("create log-symlink fixture");
        let missing_target = directory.path().join("offline-volume");
        let link = directory.path().join("logs");
        symlink(&missing_target, &link).expect("create broken log symlink");

        assert!(ensure_logs_path_exists(&link).is_err());
        assert!(
            fs::symlink_metadata(&link)
                .expect("inspect preserved log symlink")
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn test_build_docker_compose_args_basic() {
        let args = build_docker_compose_args("start", "", vec![]);
        assert_eq!(args, vec!["start"]);
    }

    #[test]
    fn test_build_docker_compose_args_with_flag() {
        let args = build_docker_compose_args("rm", "-f", vec![]);
        assert_eq!(args, vec!["rm", "-f"]);
    }

    #[test]
    fn test_build_docker_compose_args_with_services() {
        let args = build_docker_compose_args(
            "stop",
            "",
            vec!["aether-io".to_string(), "aether-automation".to_string()],
        );
        assert_eq!(args, vec!["stop", "aether-io", "aether-automation"]);
    }

    #[test]
    fn test_build_docker_compose_args_filters_all() {
        let args = build_docker_compose_args("stop", "", vec!["all".to_string()]);
        assert_eq!(args, vec!["stop"]);
    }

    #[test]
    fn test_build_docker_compose_args_filters_all_case_insensitive() {
        let args = build_docker_compose_args(
            "stop",
            "",
            vec![
                "ALL".to_string(),
                "All".to_string(),
                "aether-io".to_string(),
            ],
        );
        assert_eq!(args, vec!["stop", "aether-io"]);
    }

    #[test]
    fn test_service_commands_start_default() -> Result<()> {
        assert!(matches!(
            ServiceCli::try_parse_from(["services", "start"])?.command,
            ServiceCommands::Start { services } if services.is_empty()
        ));
        Ok(())
    }

    #[test]
    fn optional_extensions_are_never_implicit_refresh_targets() {
        assert!(!service_is_targeted(&[], "timescaledb"));
        assert!(service_is_targeted(
            &["timescaledb".to_string()],
            "timescaledb"
        ));
    }

    #[test]
    fn optional_container_aliases_map_to_compose_service_names() {
        assert_eq!(compose_service_target("aether-timescaledb"), "timescaledb");
        assert_eq!(compose_service_target("aether-io"), "aether-io");
    }

    #[test]
    fn test_service_commands_logs_defaults() -> Result<()> {
        assert!(matches!(
            ServiceCli::try_parse_from(["services", "logs", "aether-io"])?.command,
            ServiceCommands::Logs { service, follow: false, tail } if service == "aether-io" && tail == "100"
        ));
        Ok(())
    }

    #[test]
    fn test_service_commands_refresh_smart_mode() -> Result<()> {
        assert!(matches!(
            ServiceCli::try_parse_from(["services", "refresh", "--pull", "--smart"])?.command,
            ServiceCommands::Refresh { services, pull: true, smart: true } if services.is_empty()
        ));
        Ok(())
    }

    #[test]
    fn test_service_commands_clean_with_volumes() -> Result<()> {
        assert!(matches!(
            ServiceCli::try_parse_from(["services", "clean", "--volumes"])?.command,
            ServiceCommands::Clean { volumes: true }
        ));
        Ok(())
    }

    #[test]
    fn build_systemctl_args_maps_start_to_all_units_via_target() {
        let args = build_systemctl_args("start", &[]);
        assert_eq!(args, vec!["start", "aether.target"]);
    }

    #[test]
    fn build_systemctl_args_maps_named_services_to_unit_names() {
        let args = build_systemctl_args(
            "restart",
            &["aether-io".to_string(), "aether-automation".to_string()],
        );
        assert_eq!(args, vec!["restart", "aether-io", "aether-automation"]);
    }

    #[test]
    fn build_systemctl_args_status_defaults_to_target() {
        let args = build_systemctl_args("status", &[]);
        assert_eq!(args, vec!["status", "aether.target"]);
    }
}
