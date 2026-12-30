use anyhow::{Context, Result};
use aws_sdk_ecs::Client as EcsClient;
use std::collections::HashMap;

use crate::config::Config;

/// Whether a container definition uses any field the flat single-container
/// export form cannot represent, and must therefore export through the
/// containers[] form instead. Pulled out as its own function so the decision
/// is testable without an AWS client -- ContainerDefinition::builder() is a
/// pure local constructor.
fn container_uses_new_fields(cd: &aws_sdk_ecs::types::ContainerDefinition) -> bool {
    cd.user().is_some()
        || cd.readonly_root_filesystem().unwrap_or(false)
        || !cd.entry_point().is_empty()
        || !cd.depends_on().is_empty()
        || cd.linux_parameters().is_some()
        || !cd.mount_points().is_empty()
        || !port_mappings_are_simple(cd)
}

/// Whether the container's port mappings fit the flat `port: N` shorthand:
/// none, or exactly one plain TCP mapping with nothing but a container port.
///
/// Anything else (a second mapping, UDP, a `name`, an `appProtocol`) cannot be
/// written as `port`, so the container has to export through `containers[]`
/// with a `ports` list. Gating on this keeps simple services exporting exactly
/// as before. It also matters for correctness: a single container whose only
/// mapping carries a Service Connect `name` would otherwise take the flat
/// branch, which reads nothing but the port number, and the name would be
/// dropped on reapply.
fn port_mappings_are_simple(cd: &aws_sdk_ecs::types::ContainerDefinition) -> bool {
    use aws_sdk_ecs::types::TransportProtocol;
    match cd.port_mappings() {
        [] => true,
        [pm] => {
            pm.container_port().is_some()
                && pm.name().is_none()
                && pm.app_protocol().is_none()
                && pm.container_port_range().is_none()
                && matches!(pm.protocol(), None | Some(TransportProtocol::Tcp))
                && pm
                    .host_port()
                    .is_none_or(|h| h == 0 || Some(h) == pm.container_port())
        }
        _ => false,
    }
}

/// Read a container's port mappings into `(port, ports)`: the shorthand when
/// it is enough, otherwise the full list. Refuses what the spec cannot hold
/// instead of dropping it, like the rest of this module.
fn port_specs(
    container: &str,
    cd: &aws_sdk_ecs::types::ContainerDefinition,
) -> Result<(u16, Vec<crate::apply::PortSpec>)> {
    use crate::apply::{PortAppProtocol, PortProtocol, PortSpec};
    use aws_sdk_ecs::types::{ApplicationProtocol, TransportProtocol};

    if port_mappings_are_simple(cd) {
        let port = cd
            .port_mappings()
            .first()
            .and_then(|p| p.container_port())
            .unwrap_or(0) as u16;
        return Ok((port, Vec::new()));
    }

    let mut ports = Vec::new();
    for pm in cd.port_mappings() {
        if let Some(range) = pm.container_port_range() {
            anyhow::bail!(
                "container '{container}' uses containerPortRange '{range}', which this spec cannot represent. Export refused rather than silently dropping it"
            );
        }
        let container_port = pm.container_port().with_context(|| {
            format!("container '{container}' has a port mapping without a containerPort")
        })?;
        let container_port = u16::try_from(container_port)
            .ok()
            .filter(|p| *p != 0)
            .with_context(|| {
                format!(
                    "container '{container}' has containerPort {container_port}, outside 1-65535"
                )
            })?;
        if let Some(host) = pm.host_port() {
            if host != 0 && host != i32::from(container_port) {
                anyhow::bail!(
                    "container '{container}' maps containerPort {container_port} to hostPort {host}, which this spec cannot represent. Export refused rather than silently resetting hostPort"
                );
            }
        }
        let protocol = match pm.protocol() {
            None | Some(TransportProtocol::Tcp) => PortProtocol::Tcp,
            Some(TransportProtocol::Udp) => PortProtocol::Udp,
            Some(other) => anyhow::bail!(
                "container '{container}' port {container_port} uses protocol '{}', which this spec cannot represent",
                other.as_str()
            ),
        };
        let app_protocol = match pm.app_protocol() {
            None => None,
            Some(ApplicationProtocol::Http) => Some(PortAppProtocol::Http),
            Some(ApplicationProtocol::Http2) => Some(PortAppProtocol::Http2),
            Some(ApplicationProtocol::Grpc) => Some(PortAppProtocol::Grpc),
            Some(other) => anyhow::bail!(
                "container '{container}' port {container_port} uses appProtocol '{}', which this spec cannot represent",
                other.as_str()
            ),
        };
        // apply refuses appProtocol on a UDP mapping, so exporting one would
        // produce a spec that cannot be reapplied.
        if protocol == PortProtocol::Udp && app_protocol.is_some() {
            anyhow::bail!(
                "container '{container}' port {container_port} sets appProtocol on a UDP mapping, which this spec cannot represent. Export refused rather than emitting a spec that apply rejects"
            );
        }
        ports.push(PortSpec {
            container_port,
            name: pm.name().map(|n| n.to_string()),
            protocol,
            app_protocol,
        });
    }
    Ok((0, ports))
}

/// Convert one ECS container definition into a `ContainerSpec`.
///
/// One function rather than three hand-copied blocks. The previous shape had
/// this mapping duplicated across the multi-container loop, the
/// single-container-with-new-fields branch, and the flat branch, which is the
/// drift that produced this PR's original export bug (new fields added to one
/// branch only) and contributed to the `containerName` round-trip break. Any
/// future field is now added once, and every export path shares the same
/// lossless-or-refuse policy.
fn container_to_spec(
    cd: &aws_sdk_ecs::types::ContainerDefinition,
) -> Result<crate::apply::ContainerSpec> {
    let name = cd.name().unwrap_or("app").to_string();

    let mut env: HashMap<String, String> = HashMap::new();
    for kv in cd.environment() {
        if let (Some(k), Some(v)) = (kv.name(), kv.value()) {
            env.insert(k.to_string(), v.to_string());
        }
    }

    let mut secrets: HashMap<String, String> = HashMap::new();
    for sec in cd.secrets() {
        secrets.insert(sec.name().to_string(), sec.value_from().to_string());
    }

    let log_group = cd
        .log_configuration()
        .and_then(|lc| lc.options())
        .and_then(|opts| opts.get("awslogs-group"))
        .map(|s| s.to_string());

    let (port, ports) = port_specs(&name, cd)?;

    let vec_or_none = |v: &[String]| -> Option<Vec<String>> {
        if v.is_empty() {
            None
        } else {
            Some(v.to_vec())
        }
    };

    let mut depends_on: Vec<crate::apply::DependsOn> = Vec::new();
    for d in cd.depends_on() {
        // An externally created task definition can legally use HEALTHY, which
        // this spec parses but refuses on apply. Carrying it through would emit
        // a spec that cannot be reapplied, so it is dropped -- but loudly:
        // dropping a startup-ordering constraint in silence is how an app
        // container ends up running before its dependency is ready.
        let condition = match d.condition() {
            aws_sdk_ecs::types::ContainerCondition::Start => {
                crate::apply::DependsOnCondition::Start
            }
            aws_sdk_ecs::types::ContainerCondition::Success => {
                crate::apply::DependsOnCondition::Success
            }
            aws_sdk_ecs::types::ContainerCondition::Complete => {
                crate::apply::DependsOnCondition::Complete
            }
            other => {
                eprintln!(
                    "  \u{26a0}\u{fe0f}  dropping dependsOn {} -> {} (condition {}): not representable in this spec, so the exported YAML does not preserve that startup ordering",
                    name,
                    d.container_name(),
                    other.as_str()
                );
                continue;
            }
        };
        depends_on.push(crate::apply::DependsOn {
            container_name: d.container_name().to_string(),
            condition,
        });
    }

    let linux_parameters = match cd.linux_parameters() {
        None => None,
        Some(lp) => {
            // Refuse any non-capabilities LinuxParameters field rather than
            // silently dropping it on export (same lossless-or-refuse policy as
            // capabilities.add and unsupported volume types).
            let unsupported_field = if !lp.devices().is_empty() {
                Some("devices")
            } else if lp.init_process_enabled() == Some(true) {
                Some("initProcessEnabled")
            } else if lp.shared_memory_size().is_some() {
                Some("sharedMemorySize")
            } else if !lp.tmpfs().is_empty() {
                Some("tmpfs")
            } else if lp.max_swap().is_some() {
                Some("maxSwap")
            } else if lp.swappiness().is_some() {
                Some("swappiness")
            } else {
                None
            };
            if let Some(field) = unsupported_field {
                anyhow::bail!(
                    "container '{}' uses linuxParameters.{}, which this spec cannot represent. Export refused rather than silently dropping it",
                    name,
                    field
                );
            }

            match lp.capabilities() {
                None => None,
                Some(c) => {
                    if !c.add().is_empty() {
                        anyhow::bail!(
                            "container '{}' adds Linux capabilities ({}), which this spec cannot represent. Export refused rather than silently dropping them",
                            name,
                            c.add().join(", ")
                        );
                    }
                    // apply's validate() hard-rejects anything outside its known
                    // capability list, so exporting a name it does not know would
                    // produce a spec that fails on reapply with a "typo" error naming a
                    // value the user never typed.
                    for cap in c.drop() {
                        if !crate::apply::is_known_capability(cap) {
                            anyhow::bail!(
                                "container '{}' drops Linux capability '{}', which this spec's validation does not recognise. Export refused rather than emitting a spec that cannot be reapplied",
                                name,
                                cap
                            );
                        }
                    }
                    Some(crate::apply::LinuxParameters {
                        capabilities_drop: c.drop().iter().map(|s| s.to_string()).collect(),
                    })
                }
            }
        }
    };

    let mut mount_points: std::collections::BTreeMap<String, crate::apply::MountPointSpec> =
        std::collections::BTreeMap::new();
    for mp in cd.mount_points() {
        if let (Some(cp), Some(sv)) = (mp.container_path(), mp.source_volume()) {
            // Preserve readOnly. Dropping it silently turned a read-only mount
            // into a writable one on reapply.
            let spec = if mp.read_only().unwrap_or(false) {
                crate::apply::MountPointSpec::Detailed(crate::apply::DetailedMountPoint {
                    source_volume: sv.to_string(),
                    read_only: true,
                })
            } else {
                crate::apply::MountPointSpec::Volume(sv.to_string())
            };
            mount_points.insert(cp.to_string(), spec);
        }
    }

    Ok(crate::apply::ContainerSpec {
        name,
        image: cd.image().unwrap_or("?").to_string(),
        essential: cd.essential().unwrap_or(true),
        port,
        ports,
        command: vec_or_none(cd.command()),
        entry_point: vec_or_none(cd.entry_point()),
        env,
        secrets,
        log_group,
        user: cd.user().map(|s| s.to_string()),
        readonly_root_filesystem: cd.readonly_root_filesystem().unwrap_or(false),
        depends_on,
        linux_parameters,
        mount_points,
    })
}

pub async fn run(
    config: &aws_config::SdkConfig,
    cfg: &Config,
    name: &str,
    output: Option<&str>,
    json: bool,
) -> Result<()> {
    let target = cfg
        .aliases
        .get(name)
        .context(format!("alias '{name}' not found"))?
        .clone();

    let parts: Vec<&str> = target.splitn(4, '/').collect();
    let (cluster, service) = match parts.len() {
        2..=4 => (parts[0], parts[1]),
        _ => anyhow::bail!("invalid alias target"),
    };

    let ecs = EcsClient::new(config);
    let spec = build_spec(&ecs, cluster, service).await?;

    let out = if json {
        serde_json::to_string_pretty(&spec).context("failed to serialize JSON")?
    } else {
        serde_yaml::to_string(&spec).context("failed to serialize YAML")?
    };

    match output {
        Some(out_file) => {
            std::fs::write(out_file, &out)?;
            eprintln!("✓ Exported {cluster}/{service} → {out_file}");
        }
        None => {
            print!("{out}");
        }
    }
    Ok(())
}

async fn build_spec(
    ecs: &EcsClient,
    cluster: &str,
    service: &str,
) -> Result<crate::apply::ServiceSpec> {
    // Get service details
    let svc_resp = ecs
        .describe_services()
        .cluster(cluster)
        .services(service)
        .send()
        .await
        .context("DescribeServices failed")?;

    let svc = svc_resp.services().first().context("service not found")?;

    let task_def_arn = svc.task_definition().context("no task definition")?;
    let desired_count = svc.desired_count();
    let exec_enabled = svc.enable_execute_command();

    // Get network config
    let net = svc
        .network_configuration()
        .and_then(|n| n.awsvpc_configuration());
    let subnets: Vec<String> = net
        .map(|n| n.subnets().iter().map(|s| s.to_string()).collect())
        .unwrap_or_default();
    let security_groups: Vec<String> = net
        .map(|n| n.security_groups().iter().map(|s| s.to_string()).collect())
        .unwrap_or_default();
    let assign_public_ip = net
        .and_then(|n| n.assign_public_ip())
        .map(|a| a.as_str() == "ENABLED")
        .unwrap_or(false);

    // Get capacity provider
    let capacity = svc
        .capacity_provider_strategy()
        .first()
        .map(|s| s.capacity_provider())
        .unwrap_or("FARGATE")
        .to_string();

    // Get task definition
    let td_resp = ecs
        .describe_task_definition()
        .task_definition(task_def_arn)
        .send()
        .await
        .context("DescribeTaskDefinition failed")?;

    let td = td_resp.task_definition().context("no task definition")?;
    let cpu = td.cpu().unwrap_or("256").to_string();
    let memory = td.memory().unwrap_or("512").to_string();
    let execution_role = td.execution_role_arn().map(|s| s.to_string());
    let task_role = td.task_role_arn().map(|s| s.to_string());

    let volumes: Vec<crate::apply::VolumeSpec> = td
        .volumes()
        .iter()
        .map(|v| {
            let name = v
                .name()
                .context("task definition contains a volume with no name")?
                .to_string();

            // Refuse to export what this spec cannot express, rather than
            // emitting a name-only volume that silently becomes empty
            // task-local scratch on reapply. Before this check, exporting an
            // EFS-backed service produced a spec that deployed with no EFS
            // mount at all and no indication anything was lost.
            if v.docker_volume_configuration().is_some() {
                anyhow::bail!(
                    "volume '{name}' uses dockerVolumeConfiguration, which this spec cannot represent (and which is EC2-only, not Fargate). Export refused rather than silently converting it to empty scratch storage"
                );
            }
            if v.fsx_windows_file_server_volume_configuration().is_some() {
                anyhow::bail!(
                    "volume '{name}' uses an FSx for Windows File Server configuration, which this spec cannot represent. Export refused rather than silently converting it to empty scratch storage"
                );
            }
            if let Some(host) = v.host() {
                if host.source_path().is_some() {
                    anyhow::bail!(
                        "volume '{name}' is a bind mount with a host sourcePath, which this spec cannot represent (and which is EC2-only, not Fargate). Export refused rather than silently converting it to empty scratch storage"
                    );
                }
            }
            if v.configured_at_launch() == Some(true) {
                // Carrying this through would be worse than refusing it:
                // configuredAtLaunch on the task definition is only half of an
                // EBS attachment, and this tool does not send the other half
                // (volumeConfigurations on Create/UpdateService). A reapplied
                // spec would register successfully and produce tasks with no
                // volume where the application expects one.
                anyhow::bail!(
                    "volume '{name}' is configuredAtLaunch (an EBS volume attached at deployment time), which this spec cannot represent: reapplying it would register the task definition without the volumeConfigurations needed to actually attach the volume. Export refused rather than producing a spec that deploys without the volume"
                );
            }

            let efs = match v.efs_volume_configuration() {
                None => None,
                Some(e) => {
                    if e.transit_encryption_port().is_some() {
                        anyhow::bail!(
                            "volume '{name}' sets an EFS transitEncryptionPort, which this spec cannot represent. Export refused rather than silently reverting it to the default port"
                        );
                    }
                    let auth = e.authorization_config();
                    let toggle = |v: &str| -> Result<crate::apply::EfsToggle> {
                        match v {
                            "ENABLED" => Ok(crate::apply::EfsToggle::Enabled),
                            "DISABLED" => Ok(crate::apply::EfsToggle::Disabled),
                            other => anyhow::bail!(
                                "volume '{name}' has an EFS setting this spec does not model: '{other}'"
                            ),
                        }
                    };
                    Some(crate::apply::EfsVolumeSpec {
                        file_system_id: e.file_system_id().to_string(),
                        root_directory: e.root_directory().map(|s| s.to_string()),
                        transit_encryption: e
                            .transit_encryption()
                            .map(|t| toggle(t.as_str()))
                            .transpose()?,
                        access_point_id: auth
                            .and_then(|a| a.access_point_id())
                            .map(|s| s.to_string()),
                        iam: auth
                            .and_then(|a| a.iam())
                            .map(|i| toggle(i.as_str()))
                            .transpose()?,
                    })
                }
            };

            Ok(crate::apply::VolumeSpec { name, efs })
        })
        .collect::<Result<Vec<_>>>()?;

    let arch = td
        .runtime_platform()
        .and_then(|rp| rp.cpu_architecture())
        .map(|a| a.as_str().to_string())
        .unwrap_or_else(|| "X86_64".to_string());

    // Get container definitions (skip service-connect sidecars)
    let app_containers: Vec<_> = td
        .container_definitions()
        .iter()
        .filter(|c| {
            !c.name()
                .unwrap_or_default()
                .starts_with("ecs-service-connect-")
        })
        .collect();

    let (image, container_name, port, command, env, secrets, log_group, containers) =
        if app_containers.len() > 1 {
            // Multi-container: export as containers array
            let mut cs_vec = Vec::new();
            for cd in &app_containers {
                cs_vec.push(container_to_spec(cd)?);
            }
            (
                String::new(),
                "app".to_string(),
                0u16,
                None,
                HashMap::new(),
                HashMap::new(),
                None,
                Some(cs_vec),
            )
        } else {
            // Exactly one app container. Whether this exports through the
            // legacy flat fields or the containers[] form depends on whether
            // that one container actually uses any of the fields the flat
            // form cannot represent.
            //
            // The bug this replaced: gating on `app_containers.len() > 1`
            // meant a single container using `user`, `readonlyRootFilesystem`,
            // `entryPoint`, `dependsOn`, `linuxParameters`, or `mountPoints`
            // took the flat-field branch below, which reads none of them --
            // exporting silently dropped every one of those fields. A
            // one-container hardened service (non-root, read-only rootfs,
            // dropped capabilities) would round-trip through `export` then
            // `apply` back to root, writable, full capabilities, with no
            // error and no field left to notice the loss from.
            let cd = app_containers.first().context("no app container")?;
            let uses_new_fields = container_uses_new_fields(cd);

            if uses_new_fields {
                let cs = container_to_spec(cd)?;
                (
                    String::new(),
                    "app".to_string(),
                    0u16,
                    None,
                    HashMap::new(),
                    HashMap::new(),
                    None,
                    Some(vec![cs]),
                )
            } else {
                // Original behavior: none of the new fields are in use, so the
                // flat single-container form round-trips exactly as before
                // this PR.
                let image = cd.image().unwrap_or("?").to_string();
                let cn = cd.name().unwrap_or("app").to_string();
                let port = cd
                    .port_mappings()
                    .first()
                    .map(|p| p.container_port().unwrap_or(0) as u16)
                    .unwrap_or(0);
                let command: Option<Vec<String>> = {
                    let cmds = cd.command();
                    if cmds.is_empty() {
                        None
                    } else {
                        Some(cmds.iter().map(|s| s.to_string()).collect())
                    }
                };
                let mut env: HashMap<String, String> = HashMap::new();
                for kv in cd.environment() {
                    if let (Some(k), Some(v)) = (kv.name(), kv.value()) {
                        env.insert(k.to_string(), v.to_string());
                    }
                }
                let mut secrets: HashMap<String, String> = HashMap::new();
                for s in cd.secrets() {
                    secrets.insert(s.name().to_string(), s.value_from().to_string());
                }
                let log_group = cd
                    .log_configuration()
                    .and_then(|lc| lc.options())
                    .and_then(|opts| opts.get("awslogs-group"))
                    .map(|s| s.to_string());
                (image, cn, port, command, env, secrets, log_group, None)
            }
        };

    // Build YAML
    let spec = crate::apply::ServiceSpec {
        api_version: Some("ecsctl/v1".to_string()),
        kind: Some("Service".to_string()),
        metadata: crate::apply::Metadata {
            name: service.to_string(),
            cluster: cluster.to_string(),
        },
        spec: crate::apply::Spec {
            image,
            cpu,
            memory,
            arch,
            capacity,
            desired_count,
            exec_enabled,
            env,
            secrets,
            log_group,
            execution_role_arn: execution_role,
            task_role_arn: task_role,
            subnets: Some(subnets),
            security_groups: Some(security_groups),
            assign_public_ip,
            // In multi-container mode the flat container fields are not used,
            // and apply now refuses a spec that sets them alongside
            // containers[] -- so emitting the hardcoded default here made
            // export produce a spec its own apply rejected.
            container_name: if containers.is_some() {
                None
            } else {
                Some(container_name)
            },
            port,
            command,
            containers,
            volumes,
        },
    };

    Ok(spec)
}

/// Export a service to YAML string (used by clone).
pub async fn export_to_yaml(
    config: &aws_config::SdkConfig,
    cfg: &Config,
    name: &str,
) -> Result<String> {
    let target = cfg
        .aliases
        .get(name)
        .context(format!("alias '{name}' not found"))?
        .clone();

    let parts: Vec<&str> = target.splitn(4, '/').collect();
    let (cluster, service) = match parts.len() {
        2..=4 => (parts[0], parts[1]),
        _ => anyhow::bail!("invalid alias target"),
    };

    let ecs = EcsClient::new(config);
    let spec = build_spec(&ecs, cluster, service).await?;

    serde_yaml::to_string(&spec).context("failed to serialize YAML")
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_ecs::types::{
        ContainerCondition, ContainerDefinition, ContainerDependency, Device, KernelCapabilities,
        LinuxParameters, MountPoint, Tmpfs,
    };

    #[test]
    fn test_plain_container_does_not_use_new_fields() {
        let cd = ContainerDefinition::builder()
            .name("app")
            .image("app:latest")
            .essential(true)
            .build();
        assert!(!container_uses_new_fields(&cd));
    }

    #[test]
    fn test_user_triggers_containers_form() {
        let cd = ContainerDefinition::builder()
            .name("app")
            .image("app:latest")
            .user("1000")
            .build();
        assert!(container_uses_new_fields(&cd));
    }

    #[test]
    fn test_readonly_root_filesystem_triggers_containers_form() {
        let cd = ContainerDefinition::builder()
            .name("app")
            .image("app:latest")
            .readonly_root_filesystem(true)
            .build();
        assert!(container_uses_new_fields(&cd));
    }

    #[test]
    fn test_entry_point_triggers_containers_form() {
        let cd = ContainerDefinition::builder()
            .name("app")
            .image("app:latest")
            .entry_point("/bin/sh".to_string())
            .build();
        assert!(container_uses_new_fields(&cd));
    }

    #[test]
    fn test_depends_on_triggers_containers_form() {
        let cd = ContainerDefinition::builder()
            .name("app")
            .image("app:latest")
            .depends_on(
                ContainerDependency::builder()
                    .container_name("init")
                    .condition(ContainerCondition::Success)
                    .build()
                    .unwrap(),
            )
            .build();
        assert!(container_uses_new_fields(&cd));
    }

    #[test]
    fn test_linux_parameters_triggers_containers_form() {
        let cd = ContainerDefinition::builder()
            .name("app")
            .image("app:latest")
            .linux_parameters(
                LinuxParameters::builder()
                    .capabilities(KernelCapabilities::builder().drop("ALL").build())
                    .build(),
            )
            .build();
        assert!(container_uses_new_fields(&cd));
    }

    /// The gap that let three separate round-trip breaks ship with green CI:
    /// nothing built an exported spec and ran it back through validate(). This
    /// closes it without an AWS client -- ContainerDefinition::builder() and
    /// ServiceSpec::validate() are both pure.
    #[test]
    fn exported_container_spec_round_trips_through_validate() {
        let init = ContainerDefinition::builder()
            .name("init-perms")
            .image("app:latest")
            .essential(false)
            .user("0")
            .entry_point("/bin/sh".to_string())
            .entry_point("-c".to_string())
            .command("chown 1000:1000 /workspace".to_string())
            .mount_points(
                MountPoint::builder()
                    .source_volume("workspace")
                    .container_path("/workspace")
                    .build(),
            )
            .build();

        let app = ContainerDefinition::builder()
            .name("app")
            .image("app:latest")
            .essential(true)
            .user("1000")
            .readonly_root_filesystem(true)
            .depends_on(
                ContainerDependency::builder()
                    .container_name("init-perms")
                    .condition(ContainerCondition::Success)
                    .build()
                    .unwrap(),
            )
            .linux_parameters(
                LinuxParameters::builder()
                    .capabilities(KernelCapabilities::builder().drop("ALL").build())
                    .build(),
            )
            .mount_points(
                MountPoint::builder()
                    .source_volume("workspace")
                    .container_path("/workspace")
                    .read_only(true)
                    .build(),
            )
            .build();

        let containers = vec![
            container_to_spec(&init).expect("init container should convert"),
            container_to_spec(&app).expect("app container should convert"),
        ];

        // Assemble the spec the way build_spec does for a multi-container
        // service, then round-trip it: serialise, parse back, validate.
        let spec = crate::apply::ServiceSpec {
            api_version: Some("ecsctl/v1".to_string()),
            kind: Some("Service".to_string()),
            metadata: crate::apply::Metadata {
                name: "svc".to_string(),
                cluster: "cl".to_string(),
            },
            spec: crate::apply::Spec {
                image: String::new(),
                cpu: "1024".to_string(),
                memory: "2048".to_string(),
                arch: "X86_64".to_string(),
                capacity: "FARGATE".to_string(),
                desired_count: 1,
                exec_enabled: false,
                env: HashMap::new(),
                secrets: HashMap::new(),
                log_group: None,
                execution_role_arn: None,
                task_role_arn: None,
                subnets: None,
                security_groups: None,
                assign_public_ip: false,
                container_name: None,
                port: 0,
                command: None,
                containers: Some(containers),
                volumes: vec![crate::apply::VolumeSpec {
                    name: "workspace".to_string(),
                    efs: None,
                }],
            },
        };

        let yaml = serde_yaml::to_string(&spec).expect("exported spec should serialise");
        let reparsed: crate::apply::ServiceSpec =
            serde_yaml::from_str(&yaml).expect("exported spec should parse back");
        reparsed
            .validate()
            .expect("an exported spec must be one apply accepts");

        // And the security-relevant details must survive the trip.
        let out = reparsed.spec.containers.as_ref().unwrap();
        let app_out = out.iter().find(|c| c.name == "app").unwrap();
        assert_eq!(app_out.user.as_deref(), Some("1000"));
        assert!(app_out.readonly_root_filesystem);
        assert_eq!(
            app_out.linux_parameters.as_ref().unwrap().capabilities_drop,
            vec!["ALL".to_string()]
        );
        assert_eq!(app_out.depends_on[0].container_name, "init-perms");
        assert!(
            app_out.mount_points.get("/workspace").unwrap().read_only(),
            "readOnly must survive export"
        );
    }

    #[test]
    fn healthy_condition_is_dropped_not_carried_into_an_unappliable_spec() {
        // Policy pinned by test: apply refuses HEALTHY, so export must not emit
        // it. Without this, a future change could carry it through and every
        // export of such a service would produce a spec that fails on reapply.
        let cd = ContainerDefinition::builder()
            .name("app")
            .image("app:latest")
            .essential(true)
            .depends_on(
                ContainerDependency::builder()
                    .container_name("sidecar")
                    .condition(ContainerCondition::Healthy)
                    .build()
                    .unwrap(),
            )
            .build();
        let spec = container_to_spec(&cd).expect("should convert, dropping the condition");
        assert!(
            spec.depends_on.is_empty(),
            "HEALTHY must be dropped rather than emitted as something apply rejects"
        );
    }

    #[test]
    fn added_capabilities_refuse_the_export() {
        let cd = ContainerDefinition::builder()
            .name("app")
            .image("app:latest")
            .linux_parameters(
                LinuxParameters::builder()
                    .capabilities(KernelCapabilities::builder().add("SYS_PTRACE").build())
                    .build(),
            )
            .build();
        assert!(
            container_to_spec(&cd).is_err(),
            "capabilities.add is not representable, so export must refuse rather than drop it"
        );
    }

    #[test]
    fn linux_parameters_devices_refuses_export() {
        let cd = ContainerDefinition::builder()
            .name("gpu-worker")
            .image("app:latest")
            .linux_parameters(
                LinuxParameters::builder()
                    .devices(Device::builder().host_path("/dev/xvda").build().unwrap())
                    .build(),
            )
            .build();
        let err = container_to_spec(&cd).unwrap_err().to_string();
        assert!(err.contains("gpu-worker"), "unexpected error: {err}");
        assert!(
            err.contains("linuxParameters.devices"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn linux_parameters_init_process_enabled_refuses_export() {
        let cd = ContainerDefinition::builder()
            .name("web")
            .image("app:latest")
            .linux_parameters(
                LinuxParameters::builder()
                    .init_process_enabled(true)
                    .build(),
            )
            .build();
        let err = container_to_spec(&cd).unwrap_err().to_string();
        assert!(err.contains("web"), "unexpected error: {err}");
        assert!(
            err.contains("linuxParameters.initProcessEnabled"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn linux_parameters_shared_memory_size_refuses_export() {
        let cd = ContainerDefinition::builder()
            .name("chrome")
            .image("app:latest")
            .linux_parameters(LinuxParameters::builder().shared_memory_size(256).build())
            .build();
        let err = container_to_spec(&cd).unwrap_err().to_string();
        assert!(err.contains("chrome"), "unexpected error: {err}");
        assert!(
            err.contains("linuxParameters.sharedMemorySize"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn linux_parameters_tmpfs_refuses_export() {
        // Also covers the case where capabilities.drop is present alongside an
        // unsupported LinuxParameters field: the export must still refuse.
        let cd = ContainerDefinition::builder()
            .name("api")
            .image("app:latest")
            .linux_parameters(
                LinuxParameters::builder()
                    .capabilities(KernelCapabilities::builder().drop("ALL").build())
                    .tmpfs(
                        Tmpfs::builder()
                            .container_path("/tmp")
                            .size(64)
                            .build()
                            .unwrap(),
                    )
                    .build(),
            )
            .build();
        let err = container_to_spec(&cd).unwrap_err().to_string();
        assert!(err.contains("api"), "unexpected error: {err}");
        assert!(
            err.contains("linuxParameters.tmpfs"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn linux_parameters_max_swap_refuses_export() {
        let cd = ContainerDefinition::builder()
            .name("batch")
            .image("app:latest")
            .linux_parameters(LinuxParameters::builder().max_swap(512).build())
            .build();
        let err = container_to_spec(&cd).unwrap_err().to_string();
        assert!(err.contains("batch"), "unexpected error: {err}");
        assert!(
            err.contains("linuxParameters.maxSwap"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn linux_parameters_swappiness_refuses_export() {
        let cd = ContainerDefinition::builder()
            .name("cache")
            .image("app:latest")
            .linux_parameters(LinuxParameters::builder().swappiness(10).build())
            .build();
        let err = container_to_spec(&cd).unwrap_err().to_string();
        assert!(err.contains("cache"), "unexpected error: {err}");
        assert!(
            err.contains("linuxParameters.swappiness"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn linux_parameters_absent_empty_and_capabilities_drop_only_still_export() {
        let absent = ContainerDefinition::builder()
            .name("app")
            .image("app:latest")
            .build();
        let absent_spec = container_to_spec(&absent).expect("absent linuxParameters should export");
        assert!(absent_spec.linux_parameters.is_none());

        let empty = ContainerDefinition::builder()
            .name("app")
            .image("app:latest")
            .linux_parameters(LinuxParameters::builder().build())
            .build();
        let empty_spec = container_to_spec(&empty).expect("empty linuxParameters should export");
        assert!(empty_spec.linux_parameters.is_none());

        let init_false = ContainerDefinition::builder()
            .name("app")
            .image("app:latest")
            .linux_parameters(
                LinuxParameters::builder()
                    .init_process_enabled(false)
                    .build(),
            )
            .build();
        let init_false_spec =
            container_to_spec(&init_false).expect("initProcessEnabled=false should export");
        assert!(init_false_spec.linux_parameters.is_none());

        let drop_only = ContainerDefinition::builder()
            .name("app")
            .image("app:latest")
            .linux_parameters(
                LinuxParameters::builder()
                    .capabilities(KernelCapabilities::builder().drop("ALL").build())
                    .build(),
            )
            .build();
        let drop_spec =
            container_to_spec(&drop_only).expect("capabilities.drop-only should export");
        assert_eq!(
            drop_spec.linux_parameters.unwrap().capabilities_drop,
            vec!["ALL".to_string()]
        );
    }

    #[test]
    fn test_mount_points_trigger_containers_form() {
        let cd = ContainerDefinition::builder()
            .name("app")
            .image("app:latest")
            .mount_points(
                MountPoint::builder()
                    .source_volume("data")
                    .container_path("/data")
                    .build(),
            )
            .build();
        assert!(container_uses_new_fields(&cd));
    }

    fn pm(port: i32) -> aws_sdk_ecs::types::builders::PortMappingBuilder {
        aws_sdk_ecs::types::PortMapping::builder().container_port(port)
    }

    fn container_with(
        mappings: Vec<aws_sdk_ecs::types::PortMapping>,
    ) -> aws_sdk_ecs::types::ContainerDefinition {
        let mut b = ContainerDefinition::builder()
            .name("app")
            .image("app:latest");
        for m in mappings {
            b = b.port_mappings(m);
        }
        b.build()
    }

    #[test]
    fn test_plain_single_tcp_port_keeps_the_flat_form() {
        let cd = container_with(vec![pm(8080)
            .protocol(aws_sdk_ecs::types::TransportProtocol::Tcp)
            .host_port(8080)
            .build()]);
        assert!(!container_uses_new_fields(&cd));
        let spec = container_to_spec(&cd).unwrap();
        assert_eq!(spec.port, 8080);
        assert!(spec.ports.is_empty());
    }

    /// The round-trip break reported upstream in oablab/ecsctl#47: a single
    /// container whose only mapping carries a Service Connect name must leave
    /// the flat form, which has nowhere to put the name.
    #[test]
    fn test_named_port_triggers_containers_form_and_keeps_the_name() {
        let cd = container_with(vec![pm(8080).name("http").build()]);
        assert!(container_uses_new_fields(&cd));
        let spec = container_to_spec(&cd).unwrap();
        assert_eq!(spec.port, 0);
        assert_eq!(spec.ports.len(), 1);
        assert_eq!(spec.ports[0].name.as_deref(), Some("http"));
    }

    #[test]
    fn test_multiple_udp_and_app_protocol_mappings_are_exported_in_order() {
        use aws_sdk_ecs::types::{ApplicationProtocol, TransportProtocol};
        let cd = container_with(vec![
            pm(8080)
                .name("http")
                .app_protocol(ApplicationProtocol::Http2)
                .build(),
            pm(9090).name("metrics").build(),
            pm(5353).protocol(TransportProtocol::Udp).build(),
        ]);
        assert!(container_uses_new_fields(&cd));
        let spec = container_to_spec(&cd).unwrap();
        let got: Vec<_> = spec
            .ports
            .iter()
            .map(|p| (p.container_port, p.name.clone(), p.protocol, p.app_protocol))
            .collect();
        assert_eq!(
            got,
            vec![
                (
                    8080,
                    Some("http".to_string()),
                    crate::apply::PortProtocol::Tcp,
                    Some(crate::apply::PortAppProtocol::Http2)
                ),
                (
                    9090,
                    Some("metrics".to_string()),
                    crate::apply::PortProtocol::Tcp,
                    None
                ),
                (5353, None, crate::apply::PortProtocol::Udp, None),
            ]
        );
    }

    #[test]
    fn test_port_range_refuses_the_export() {
        let cd = container_with(vec![aws_sdk_ecs::types::PortMapping::builder()
            .container_port_range("8000-8010")
            .build()]);
        assert!(container_uses_new_fields(&cd));
        assert!(
            container_to_spec(&cd).is_err(),
            "containerPortRange is not representable, so export must refuse rather than drop it"
        );
    }

    #[test]
    fn test_app_protocol_on_a_udp_mapping_refuses_the_export() {
        use aws_sdk_ecs::types::{ApplicationProtocol, TransportProtocol};
        let cd = container_with(vec![pm(5354)
            .protocol(TransportProtocol::Udp)
            .app_protocol(ApplicationProtocol::Grpc)
            .build()]);
        assert!(container_uses_new_fields(&cd));
        let err = container_to_spec(&cd).unwrap_err().to_string();
        assert!(
            err.contains("appProtocol on a UDP mapping"),
            "error was: {err}"
        );
    }

    #[test]
    fn test_host_port_that_differs_from_container_port_refuses_the_export() {
        let cd = container_with(vec![pm(8080).host_port(18080).build()]);
        assert!(container_uses_new_fields(&cd));
        assert!(container_to_spec(&cd).is_err());
    }

    /// Export -> serialise -> parse -> validate -> register must reproduce the
    /// original mappings. This is the check that would have caught #47.
    #[test]
    fn exported_ports_round_trip_to_identical_mappings() {
        use aws_sdk_ecs::types::{ApplicationProtocol, TransportProtocol};
        let original = vec![
            pm(8080)
                .name("http")
                .protocol(TransportProtocol::Tcp)
                .app_protocol(ApplicationProtocol::Grpc)
                .build(),
            pm(5353).protocol(TransportProtocol::Udp).build(),
        ];
        let cd = container_with(original.clone());
        let spec = crate::apply::ServiceSpec {
            api_version: Some("ecsctl/v1".to_string()),
            kind: Some("Service".to_string()),
            metadata: crate::apply::Metadata {
                name: "svc".to_string(),
                cluster: "cl".to_string(),
            },
            spec: crate::apply::Spec {
                image: String::new(),
                cpu: "512".to_string(),
                memory: "1024".to_string(),
                arch: "X86_64".to_string(),
                capacity: "FARGATE".to_string(),
                desired_count: 1,
                exec_enabled: false,
                env: HashMap::new(),
                secrets: HashMap::new(),
                log_group: None,
                execution_role_arn: None,
                task_role_arn: None,
                subnets: None,
                security_groups: None,
                assign_public_ip: false,
                container_name: None,
                port: 0,
                command: None,
                containers: Some(vec![container_to_spec(&cd).unwrap()]),
                volumes: Vec::new(),
            },
        };

        let yaml = serde_yaml::to_string(&spec).unwrap();
        let reparsed: crate::apply::ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
        reparsed
            .validate()
            .expect("exported spec must be appliable");

        let cs = &reparsed.spec.containers.as_ref().unwrap()[0];
        let registered = crate::apply::build_container_def(cs, "svc", "us-east-1").unwrap();
        let got: Vec<_> = registered
            .port_mappings()
            .iter()
            .map(|p| {
                (
                    p.container_port(),
                    p.name().map(str::to_string),
                    p.protocol().cloned(),
                    p.app_protocol().cloned(),
                )
            })
            .collect();
        let want: Vec<_> = original
            .iter()
            .map(|p| {
                (
                    p.container_port(),
                    p.name().map(str::to_string),
                    // apply always sends an explicit protocol
                    Some(p.protocol().cloned().unwrap_or(TransportProtocol::Tcp)),
                    p.app_protocol().cloned(),
                )
            })
            .collect();
        assert_eq!(got, want);
    }
}
