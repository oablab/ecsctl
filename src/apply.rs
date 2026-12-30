use anyhow::{Context, Result};
use aws_sdk_ecs::Client as EcsClient;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ServiceSpec {
    pub api_version: Option<String>,
    pub kind: Option<String>,
    pub metadata: Metadata,
    pub spec: Spec,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Metadata {
    pub name: String,
    pub cluster: String,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DependsOn {
    pub container_name: String,
    pub condition: DependsOnCondition,
}

/// The four ECS container dependency conditions.
///
/// `Healthy` is present in the enum deliberately even though
/// `ServiceSpec::validate()` rejects it. Omitting the variant would make
/// `condition: HEALTHY` fail at serde-parse time with a generic "unknown
/// variant" message, losing the explanation of *why* it is refused (it needs a
/// `healthCheck` this spec cannot configure). Parsing it and rejecting it in
/// validation keeps that explanation while still giving every match on this
/// type exhaustiveness.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DependsOnCondition {
    Start,
    Complete,
    Success,
    Healthy,
}

impl DependsOnCondition {
    fn as_str(self) -> &'static str {
        match self {
            Self::Start => "START",
            Self::Complete => "COMPLETE",
            Self::Success => "SUCCESS",
            Self::Healthy => "HEALTHY",
        }
    }
}

impl std::fmt::Display for DependsOnCondition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Every Linux capability ECS accepts in `linuxParameters.capabilities.drop`,
/// per the ECS task definition parameters reference. Validated locally because
/// a typo (`SYS_ADM` for `SYS_ADMIN`) otherwise reaches AWS and comes back as
/// a client exception naming the whole request rather than the bad value.
const VALID_CAPABILITIES: &[&str] = &[
    "ALL",
    "AUDIT_CONTROL",
    "AUDIT_WRITE",
    "BLOCK_SUSPEND",
    "CHOWN",
    "DAC_OVERRIDE",
    "DAC_READ_SEARCH",
    "FOWNER",
    "FSETID",
    "IPC_LOCK",
    "IPC_OWNER",
    "KILL",
    "LEASE",
    "LINUX_IMMUTABLE",
    "MAC_ADMIN",
    "MAC_OVERRIDE",
    "MKNOD",
    "NET_ADMIN",
    "NET_BIND_SERVICE",
    "NET_BROADCAST",
    "NET_RAW",
    "SETFCAP",
    "SETGID",
    "SETPCAP",
    "SETUID",
    "SYS_ADMIN",
    "SYS_BOOT",
    "SYS_CHROOT",
    "SYS_MODULE",
    "SYS_NICE",
    "SYS_PACCT",
    "SYS_PTRACE",
    "SYS_RAWIO",
    "SYS_RESOURCE",
    "SYS_TIME",
    "SYS_TTY_CONFIG",
    "SYSLOG",
    "WAKE_ALARM",
];

/// Whether a capability name is one ECS accepts. Exposed so export can refuse
/// to emit a spec that apply's own validation would then reject.
pub fn is_known_capability(cap: &str) -> bool {
    VALID_CAPABILITIES.contains(&cap)
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LinuxParameters {
    #[serde(default)]
    pub capabilities_drop: Vec<String>,
}

/// A container's mount of a task-level volume.
///
/// Two accepted forms, because the common case deserves the short one and
/// `readOnly` needs the long one:
///
/// ```yaml
/// mountPoints:
///   /workspace: workspace            # read-write, shorthand
///   /config:
///     sourceVolume: config
///     readOnly: true
/// ```
#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DetailedMountPoint {
    pub source_volume: String,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(untagged)]
pub enum MountPointSpec {
    Volume(String),
    // A named struct rather than an inline struct variant, because
    // deny_unknown_fields is a container attribute with nowhere to live on an
    // inline variant -- serde routes unrecognised keys to __ignore instead.
    // Without it, `readonly: true` (wrong case) parsed as read_only: false and
    // registered a writable mount while reporting success: the same silent
    // loss of a read-only mount that this commit fixes on the export side,
    // arrived at from the input side.
    Detailed(DetailedMountPoint),
}

impl MountPointSpec {
    pub fn source_volume(&self) -> &str {
        match self {
            Self::Volume(v) => v,
            Self::Detailed(d) => &d.source_volume,
        }
    }

    pub fn read_only(&self) -> bool {
        match self {
            Self::Volume(_) => false,
            Self::Detailed(d) => d.read_only,
        }
    }
}

/// Transport protocol of a port mapping.
///
/// Typed rather than a free-form String: ECS documents that "any other
/// specified value" is silently treated as `tcp`, so a typo such as `ucp`
/// would register a TCP mapping and report success. Upper case matches the
/// other enums in this spec (`condition: SUCCESS`, `transitEncryption:
/// ENABLED`); lower case is accepted too because the ECS API spells it that
/// way and that is what people copy from.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "UPPERCASE")]
pub enum PortProtocol {
    #[default]
    #[serde(alias = "tcp")]
    Tcp,
    #[serde(alias = "udp")]
    Udp,
}

/// Service Connect application protocol of a port mapping.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum PortAppProtocol {
    #[serde(alias = "http")]
    Http,
    #[serde(alias = "http2")]
    Http2,
    #[serde(alias = "grpc")]
    Grpc,
}

/// One entry of a container's `ports` list.
///
/// ```yaml
/// ports:
///   - containerPort: 8080
///     name: http            # referenced by a Service Connect portName
///     appProtocol: HTTP
///   - containerPort: 5353
///     protocol: UDP
/// ```
///
/// `hostPort` is deliberately absent: on Fargate (`awsvpc`) it must equal
/// `containerPort` or be omitted, so there is nothing to choose.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PortSpec {
    pub container_port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "is_tcp")]
    pub protocol: PortProtocol,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_protocol: Option<PortAppProtocol>,
}

fn is_tcp(p: &PortProtocol) -> bool {
    *p == PortProtocol::Tcp
}

/// ECS port mapping `name` rules (API_PortMapping): up to 64 characters,
/// lowercase letters, digits, `_` and `-`, and it cannot start with `-`.
pub fn is_valid_port_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContainerSpec {
    pub name: String,
    pub image: String,
    #[serde(default = "default_essential")]
    pub essential: bool,
    #[serde(default, skip_serializing_if = "is_zero_port")]
    pub port: u16,
    /// Full port mapping list, for what the `port` shorthand cannot express:
    /// several ports, UDP, a Service Connect `name`, or `appProtocol`. Mutually
    /// exclusive with `port`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<PortSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_point: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub secrets: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_group: Option<String>,
    /// Container-level user override (e.g. "0" for root, "1000" for a fixed uid).
    /// Sidecars that need root for one-shot setup (chown, tailscaled) while the
    /// app container stays non-root need this per-container, not just at the task
    /// level, which ECS does not support anyway (there is no task-level "user").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub readonly_root_filesystem: bool,
    /// Startup ordering: this container waits for the named one to reach
    /// `condition` (START, SUCCESS, or COMPLETE) before starting. `HEALTHY`
    /// parses but is refused by validation — see `DependsOnCondition`.
    ///
    /// Without this field at all, an init container that must run and exit
    /// before the app container starts (e.g. chowning a shared volume so a
    /// non-root container can write to it) has no way to express that ordering
    /// — ECS starts every container in a task concurrently by default.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<DependsOn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linux_parameters: Option<LinuxParameters>,
    /// Shared-volume mount points, keyed by container path. Keying by path
    /// rather than using a list makes a duplicate mount path unrepresentable,
    /// and BTreeMap keeps the registered task definition's mount order stable
    /// across runs for the same spec.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub mount_points: std::collections::BTreeMap<String, MountPointSpec>,
}

fn default_essential() -> bool {
    true
}

/// EFS configuration for a task-level volume. EFS is the only non-ephemeral
/// volume type usable on Fargate (`host` and `dockerVolumeConfiguration` are
/// EC2-only, and this tool registers Fargate task definitions), so it is the
/// only one modelled here. Anything else found while exporting is refused
/// loudly rather than silently flattened to an empty scratch volume.
/// ENABLED/DISABLED, typed rather than a free-form String for the same reason
/// DependsOnCondition is: an unvalidated `enabled` or `ENABLD` otherwise reaches
/// AWS as an SDK Unknown variant and returns a ValidationException naming the
/// request rather than the value.
#[derive(Debug, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EfsToggle {
    Enabled,
    Disabled,
}

impl EfsToggle {
    fn as_str(self) -> &'static str {
        match self {
            Self::Enabled => "ENABLED",
            Self::Disabled => "DISABLED",
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EfsVolumeSpec {
    pub file_system_id: String,
    #[serde(default)]
    pub root_directory: Option<String>,
    #[serde(default)]
    pub transit_encryption: Option<EfsToggle>,
    #[serde(default)]
    pub access_point_id: Option<String>,
    #[serde(default)]
    pub iam: Option<EfsToggle>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VolumeSpec {
    pub name: String,
    /// Omitted for an ephemeral, ECS-managed scratch volume.
    ///
    /// Deliberately no `configuredAtLaunch`/EBS support: setting that flag on
    /// the task definition is only half of attaching an EBS volume -- the other
    /// half is `volumeConfigurations` on CreateService/UpdateService, which this
    /// tool does not send. Accepting the flag would register a task definition
    /// that claims a volume is configured at launch and then never supply it,
    /// producing tasks with no volume where the application expects one, with no
    /// error. Export refuses such a task definition instead (see export.rs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub efs: Option<EfsVolumeSpec>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Spec {
    // skip_serializing_if throughout the flat container fields: in
    // multi-container mode they are unused, and apply refuses a spec that sets
    // them alongside containers[], so serialising defaults made export emit a
    // document its own apply rejected.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub image: String,
    pub cpu: String,
    pub memory: String,
    #[serde(default = "default_arch")]
    pub arch: String,
    #[serde(default = "default_capacity")]
    pub capacity: String,
    #[serde(default = "default_count")]
    pub desired_count: i32,
    #[serde(default)]
    pub exec_enabled: bool,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub env: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub secrets: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_role_arn: Option<String>,
    pub task_role_arn: Option<String>,
    pub subnets: Option<Vec<String>>,
    pub security_groups: Option<Vec<String>>,
    #[serde(default)]
    pub assign_public_ip: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_name: Option<String>,
    #[serde(default = "default_port", skip_serializing_if = "is_zero_port")]
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default)]
    pub containers: Option<Vec<ContainerSpec>>,
    /// Task-level volumes, referenced by name from each container's
    /// `mountPoints`. Ephemeral ECS-managed scratch by default; set `efs` for a
    /// persistent EFS file system.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<VolumeSpec>,
}

const VALID_FARGATE_SIZING: &[(u32, &[u32])] = &[
    (256, &[512, 1024, 2048]),
    (512, &[1024, 2048, 3072, 4096]),
    (1024, &[2048, 3072, 4096, 5120, 6144, 7168, 8192]),
    (
        2048,
        &[
            4096, 5120, 6144, 7168, 8192, 9216, 10240, 11264, 12288, 13312, 14336, 15360, 16384,
        ],
    ),
    (
        4096,
        &[
            8192, 9216, 10240, 11264, 12288, 13312, 14336, 15360, 16384, 17408, 18432, 19456,
            20480, 21504, 22528, 23552, 24576, 25600, 26624, 27648, 28672, 29696, 30720,
        ],
    ),
];

impl ServiceSpec {
    pub fn validate(&self) -> Result<()> {
        let spec = &self.spec;

        // Validate arch
        match spec.arch.as_str() {
            "X86_64" | "ARM64" => {}
            other => anyhow::bail!("invalid arch '{}': expected X86_64 or ARM64", other),
        }

        // Validate capacity
        match spec.capacity.as_str() {
            "FARGATE" | "FARGATE_SPOT" => {}
            other => anyhow::bail!(
                "invalid capacity '{}': expected FARGATE or FARGATE_SPOT",
                other
            ),
        }

        // Validate cpu/memory combination
        let cpu: u32 = spec
            .cpu
            .parse()
            .context("cpu must be a number (e.g. \"256\")")?;
        let mem: u32 = spec
            .memory
            .parse()
            .context("memory must be a number (e.g. \"512\")")?;

        let valid_mems = VALID_FARGATE_SIZING
            .iter()
            .find(|(c, _)| *c == cpu)
            .map(|(_, m)| *m);

        match valid_mems {
            None => {
                let valid_cpus: Vec<_> = VALID_FARGATE_SIZING
                    .iter()
                    .map(|(c, _)| c.to_string())
                    .collect();
                anyhow::bail!(
                    "invalid cpu '{}': valid values are {}",
                    cpu,
                    valid_cpus.join(", ")
                );
            }
            Some(mems) if !mems.contains(&mem) => {
                let opts: Vec<_> = mems.iter().map(|m| m.to_string()).collect();
                anyhow::bail!(
                    "invalid memory '{}' for cpu '{}': valid values are {}",
                    mem,
                    cpu,
                    opts.join(", ")
                );
            }
            _ => {}
        }

        // Validate desiredCount
        if spec.desired_count < 0 {
            anyhow::bail!("desiredCount must be >= 0");
        }

        // When containers[] is present the flat container fields are ignored by
        // the write path. Silently ignoring them is how someone migrating from
        // single-container mode loses every environment variable: they add
        // containers[] and leave spec.env in place, apply succeeds, and the
        // variables are simply gone. Refuse instead of dropping.
        if spec.containers.is_some() {
            let mut ignored: Vec<&str> = Vec::new();
            if !spec.image.is_empty() {
                ignored.push("image");
            }
            if spec.port != 0 {
                ignored.push("port");
            }
            if spec.command.is_some() {
                ignored.push("command");
            }
            if !spec.env.is_empty() {
                ignored.push("env");
            }
            if !spec.secrets.is_empty() {
                ignored.push("secrets");
            }
            if spec.log_group.is_some() {
                ignored.push("logGroup");
            }
            if spec.container_name.is_some() {
                ignored.push("containerName");
            }
            if !ignored.is_empty() {
                anyhow::bail!(
                    "spec.containers is set, so the spec-level container fields ({}) are not used -- move them into the relevant entry under spec.containers rather than leaving them here, where they would be silently dropped",
                    ignored.join(", ")
                );
            }
        }

        // Volume checks run outside the `containers` branch on purpose: volumes
        // are registered in single-container mode too, where nothing mounts
        // them. Keeping these inside the branch meant a single-container spec
        // could declare an EFS file system that was attached to the task
        // definition and mounted nowhere -- apply reported success and the
        // application wrote to container-local storage.
        {
            let mut seen = std::collections::HashSet::with_capacity(spec.volumes.len());
            for vol in &spec.volumes {
                if !seen.insert(vol.name.as_str()) {
                    anyhow::bail!(
                        "volume name '{}' is used by more than one entry in spec.volumes",
                        vol.name
                    );
                }
                if let Some(ref efs) = vol.efs {
                    // Checked against the ECS API reference rather than assumed.
                    if efs.iam == Some(EfsToggle::Enabled)
                        && efs.transit_encryption != Some(EfsToggle::Enabled)
                    {
                        anyhow::bail!(
                            "volume '{}' sets efs.iam: ENABLED, which requires efs.transitEncryption: ENABLED (\"Transit encryption must be turned on if Amazon EFS IAM authorization is used\")",
                            vol.name
                        );
                    }
                    if efs.access_point_id.is_some() {
                        match efs.root_directory.as_deref() {
                            None | Some("/") => {}
                            Some(rd) => anyhow::bail!(
                                "volume '{}' sets both efs.accessPointId and efs.rootDirectory '{}': when an access point is used, rootDirectory must be omitted or '/', because the access point enforces its own path",
                                vol.name,
                                rd
                            ),
                        }
                    }
                }
            }

            if spec.containers.is_none() && spec.volumes.iter().any(|v| v.efs.is_some()) {
                anyhow::bail!(
                    "spec.volumes declares an EFS volume but spec.containers is absent: single-container mode has no mountPoints field, so the file system would be attached to the task definition and mounted nowhere. Use spec.containers[] to declare the mount"
                );
            }
        }

        // Validate multi-container cross-references and dependsOn conditions
        // locally, before anything is sent to AWS. Each of these previously
        // parsed and validated cleanly, then failed at RegisterTaskDefinition
        // with an AWS-worded error unrelated to the line that caused it.
        if let Some(ref containers) = spec.containers {
            if containers.is_empty() {
                anyhow::bail!(
                    "spec.containers is present but empty: specify at least one container, or omit spec.containers to use single-container mode"
                );
            }

            // Two containers sharing a name collide in the registered task
            // definition. A HashSet silently absorbs the duplicate, so check
            // by comparing lengths rather than just building one.
            {
                let mut seen = std::collections::HashSet::with_capacity(containers.len());
                for cs in containers {
                    if !seen.insert(cs.name.as_str()) {
                        anyhow::bail!(
                            "container name '{}' is used by more than one entry in spec.containers",
                            cs.name
                        );
                    }
                }
            }

            // AWS requires at least one essential container per task; an
            // all-essential:false spec parses and passes every check above,
            // then fails at RegisterTaskDefinition.
            if !containers.iter().any(|c| c.essential) {
                anyhow::bail!(
                    "spec.containers has no essential container: every task needs at least one (essential defaults to true, so this means every container explicitly sets essential: false)"
                );
            }

            let container_names: std::collections::HashSet<&str> =
                containers.iter().map(|c| c.name.as_str()).collect();
            let essential_by_name: std::collections::HashMap<&str, bool> = containers
                .iter()
                .map(|c| (c.name.as_str(), c.essential))
                .collect();
            let volume_names: std::collections::HashSet<&str> =
                spec.volumes.iter().map(|v| v.name.as_str()).collect();

            for cs in containers {
                validate_ports(cs)?;

                if let Some(ref lp) = cs.linux_parameters {
                    for cap in &lp.capabilities_drop {
                        if !VALID_CAPABILITIES.contains(&cap.as_str()) {
                            anyhow::bail!(
                                "container '{}' drops unknown Linux capability '{}': ECS accepts only the capability names in its task definition reference (ALL, SYS_ADMIN, NET_RAW, ...), and a typo here is rejected by AWS with an error that does not name the bad value",
                                cs.name,
                                cap
                            );
                        }
                    }
                }

                for dep in &cs.depends_on {
                    // Existence and self-reference first: these are true
                    // regardless of condition, and checking them after the
                    // condition-specific rule below meant a self-dependency
                    // with condition: SUCCESS on an essential container hit
                    // the essential-target error first ("set essential:
                    // false"), which is misleading advice for a spec that is
                    // also invalid for an unrelated reason -- the two errors
                    // would surface one at a time across two fix attempts.
                    if !container_names.contains(dep.container_name.as_str()) {
                        anyhow::bail!(
                            "container '{}' dependsOn references '{}', which is not defined in spec.containers",
                            cs.name,
                            dep.container_name
                        );
                    }
                    if dep.container_name == cs.name {
                        anyhow::bail!("container '{}' has a dependsOn on itself", cs.name);
                    }

                    // Verified against AWS's own reported error text (the docs
                    // page states the restriction but not which side of the
                    // dependency it binds): "A dependency container with
                    // SUCCESS or COMPLETE condition cannot be an essential
                    // container" -- the restriction is on dep.container_name
                    // (the target being waited on), not on cs (the container
                    // declaring the dependsOn). An init container with
                    // essential: false being awaited by an essential app
                    // container -- this crate's motivating case -- is legal;
                    // it is the init container itself that must be
                    // essential: false.
                    let target_essential = essential_by_name.get(dep.container_name.as_str());
                    match dep.condition {
                        DependsOnCondition::Start => {}
                        DependsOnCondition::Complete | DependsOnCondition::Success
                            if target_essential == Some(&true) =>
                        {
                            anyhow::bail!(
                                "container '{}' dependsOn '{}' with condition {}, but '{}' is essential: true. AWS rejects this combination (\"A dependency container with SUCCESS or COMPLETE condition cannot be an essential container\") -- set essential: false on '{}', or use condition: START",
                                cs.name,
                                dep.container_name,
                                dep.condition,
                                dep.container_name,
                                dep.container_name
                            )
                        }
                        DependsOnCondition::Complete | DependsOnCondition::Success => {}
                        DependsOnCondition::Healthy => anyhow::bail!(
                            "container '{}' dependsOn '{}' uses condition HEALTHY, which is not yet supported: it requires a healthCheck on '{}' that this spec has no way to configure, and would fail at RegisterTaskDefinition rather than here. Use START, SUCCESS, or COMPLETE instead",
                            cs.name,
                            dep.container_name,
                            dep.container_name
                        ),
                    }
                }

                // mount_points is a BTreeMap, so iteration order — and hence
                // which offending mount is reported first — is stable for a
                // given spec.
                for (container_path, mp) in &cs.mount_points {
                    if !volume_names.contains(mp.source_volume()) {
                        anyhow::bail!(
                            "container '{}' mounts '{}' at '{}', but '{}' is not defined in spec.volumes",
                            cs.name,
                            mp.source_volume(),
                            container_path,
                            mp.source_volume()
                        );
                    }
                }
            }

            validate_cross_container_ports(containers)?;

            // Cycle detection. Self-reference is caught above; this catches
            // the longer loops (A waits on B, B waits on A), which ECS also
            // rejects but only at RegisterTaskDefinition, and which are much
            // harder to spot by eye than a self-reference once there are more
            // than three containers.
            {
                let edges: std::collections::BTreeMap<&str, Vec<&str>> = containers
                    .iter()
                    .map(|c| {
                        (
                            c.name.as_str(),
                            c.depends_on
                                .iter()
                                .map(|d| d.container_name.as_str())
                                .collect(),
                        )
                    })
                    .collect();

                #[derive(Clone, Copy, PartialEq)]
                enum Mark {
                    Open,
                    Done,
                }

                // Iterative DFS with an explicit path, so the error can name
                // the actual cycle rather than just asserting one exists.
                let mut marks: std::collections::BTreeMap<&str, Mark> =
                    std::collections::BTreeMap::new();
                for root in edges.keys() {
                    if marks.get(root) == Some(&Mark::Done) {
                        continue;
                    }
                    let mut path: Vec<&str> = Vec::new();
                    // (node, next-child-index)
                    let mut stack: Vec<(&str, usize)> = vec![(root, 0)];
                    marks.insert(root, Mark::Open);
                    path.push(root);

                    while let Some((node, child_idx)) = stack.pop() {
                        let children = edges.get(node).map(|v| v.as_slice()).unwrap_or(&[]);
                        if child_idx < children.len() {
                            stack.push((node, child_idx + 1));
                            let child = children[child_idx];
                            match marks.get(child) {
                                Some(Mark::Open) => {
                                    // Found a back edge: the cycle is the tail
                                    // of the current path starting at `child`.
                                    let start = path.iter().position(|n| *n == child).unwrap_or(0);
                                    let mut cycle: Vec<&str> = path[start..].to_vec();
                                    cycle.push(child);
                                    anyhow::bail!(
                                        "dependsOn cycle in spec.containers: {}. ECS cannot start any container in a cycle, and rejects this at RegisterTaskDefinition",
                                        cycle.join(" -> ")
                                    );
                                }
                                Some(Mark::Done) => {}
                                None => {
                                    marks.insert(child, Mark::Open);
                                    path.push(child);
                                    stack.push((child, 0));
                                }
                            }
                        } else {
                            marks.insert(node, Mark::Done);
                            path.pop();
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

/// Local checks for a container's `port` / `ports`, so mistakes are reported
/// against the spec line that caused them instead of as a RegisterTaskDefinition
/// error naming the whole request.
fn validate_ports(cs: &ContainerSpec) -> Result<()> {
    if cs.ports.is_empty() {
        return Ok(());
    }
    if cs.port != 0 {
        anyhow::bail!(
            "container '{}' sets both port and ports: use one or the other (ports can express everything port can)",
            cs.name
        );
    }

    let mut seen_ports = std::collections::HashSet::with_capacity(cs.ports.len());
    for p in &cs.ports {
        if p.container_port == 0 {
            anyhow::bail!(
                "container '{}' has a ports entry with containerPort 0: expected 1-65535",
                cs.name
            );
        }
        // appProtocol selects the Service Connect layer-7 proxy handling
        // (HTTP/HTTP2/gRPC), which only exists for TCP ports.
        if p.protocol == PortProtocol::Udp && p.app_protocol.is_some() {
            anyhow::bail!(
                "container '{}' port {} sets appProtocol on a UDP mapping: appProtocol applies only to TCP ports, so remove it or change protocol to TCP",
                cs.name,
                p.container_port
            );
        }
        // Checked against the ECS API reference: "You can't expose the same
        // container port for multiple protocols." So the check is on the port
        // alone, not on the (port, protocol) pair.
        if !seen_ports.insert(p.container_port) {
            anyhow::bail!(
                "container '{}' lists containerPort {} more than once in ports: ECS does not allow the same container port to be mapped twice, even with different protocols",
                cs.name,
                p.container_port
            );
        }
        if let Some(ref name) = p.name {
            if !is_valid_port_name(name) {
                anyhow::bail!(
                    "container '{}' port {} has invalid name '{}': ECS allows up to 64 characters of lowercase letters, digits, '_' and '-', and the name cannot start with '-'",
                    cs.name,
                    p.container_port,
                    name
                );
            }
        }
    }
    Ok(())
}

/// Containers in one task share a network namespace (`awsvpc`), so two of them
/// cannot listen on the same port with the same protocol: the second bind
/// fails when the task starts, which shows up as a task that keeps restarting
/// rather than as an apply error. TCP and UDP sockets are separate, so the same
/// number with different protocols is allowed here. (The one-container rule in
/// `validate_ports` is stricter because ECS itself enforces it.)
///
/// Only ports declared in the spec are visible. A port the image listens on
/// without declaring it, or one used by the Service Connect proxy that ECS
/// injects, cannot be checked here.
fn validate_cross_container_ports(containers: &[ContainerSpec]) -> Result<()> {
    let mut owners: HashMap<(u16, PortProtocol), &str> = HashMap::new();
    for cs in containers {
        let mut declared: Vec<(u16, PortProtocol)> = cs
            .ports
            .iter()
            .map(|p| (p.container_port, p.protocol))
            .collect();
        // The `port` shorthand is a TCP mapping.
        if cs.port != 0 {
            declared.push((cs.port, PortProtocol::Tcp));
        }
        for key in declared {
            match owners.insert(key, cs.name.as_str()) {
                Some(other) if other != cs.name => {
                    let proto = match key.1 {
                        PortProtocol::Tcp => "TCP",
                        PortProtocol::Udp => "UDP",
                    };
                    anyhow::bail!(
                        "containers '{}' and '{}' both declare {} port {}: containers in one task share a network namespace, so the second one fails to bind and the task keeps restarting",
                        other,
                        cs.name,
                        proto,
                        key.0
                    );
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn default_arch() -> String {
    "X86_64".to_string()
}
fn default_capacity() -> String {
    "FARGATE".to_string()
}
fn default_count() -> i32 {
    1
}
fn default_port() -> u16 {
    0
}
fn is_zero_port(p: &u16) -> bool {
    *p == 0
}
fn is_false(b: &bool) -> bool {
    !*b
}

fn set_yaml_field(root: &mut serde_yaml::Value, path: &str, value: &str) -> Result<()> {
    let parts: Vec<&str> = path.split('.').collect();
    let mut current = root;

    for (i, part) in parts.iter().enumerate() {
        if i == parts.len() - 1 {
            // Check original type to preserve it
            let existing = &current[*part];
            let yaml_val = if existing.is_bool()
                || (existing.is_null() && (value == "true" || value == "false"))
            {
                serde_yaml::Value::Bool(value.parse::<bool>().unwrap_or(false))
            } else if existing.is_number() {
                // Original field is a number, keep as number
                if let Ok(n) = value.parse::<i64>() {
                    serde_yaml::Value::Number(n.into())
                } else {
                    serde_yaml::Value::String(value.to_string())
                }
            } else {
                // Default: keep as string (handles cpu/memory which are string-typed numbers)
                serde_yaml::Value::String(value.to_string())
            };
            current[*part] = yaml_val;
        } else {
            current = &mut current[*part];
            if current.is_null() {
                *current = serde_yaml::Value::Mapping(serde_yaml::Mapping::new());
            }
        }
    }
    Ok(())
}

pub(crate) fn build_container_def(
    cs: &ContainerSpec,
    service_name: &str,
    region: &str,
) -> Result<aws_sdk_ecs::types::ContainerDefinition> {
    let mut builder = aws_sdk_ecs::types::ContainerDefinition::builder()
        .name(&cs.name)
        .image(&cs.image)
        .essential(cs.essential);

    if let Some(ref cmd) = cs.command {
        builder = builder.set_command(Some(cmd.clone()));
    }

    if let Some(ref ep) = cs.entry_point {
        builder = builder.set_entry_point(Some(ep.clone()));
    }

    if let Some(ref user) = cs.user {
        builder = builder.user(user);
    }

    if cs.readonly_root_filesystem {
        builder = builder.readonly_root_filesystem(true);
    }

    for dep in &cs.depends_on {
        let condition = match dep.condition {
            DependsOnCondition::Start => aws_sdk_ecs::types::ContainerCondition::Start,
            DependsOnCondition::Success => aws_sdk_ecs::types::ContainerCondition::Success,
            DependsOnCondition::Complete => aws_sdk_ecs::types::ContainerCondition::Complete,
            // Rejected in ServiceSpec::validate() before this runs on the
            // apply path; this arm keeps the match exhaustive and is a
            // defensive stop for direct callers that bypass validate().
            DependsOnCondition::Healthy => anyhow::bail!(
                "container '{}' dependsOn '{}' uses condition HEALTHY, which is not yet supported (no way to configure the required healthCheck)",
                cs.name,
                dep.container_name
            ),
        };
        builder = builder.depends_on(
            aws_sdk_ecs::types::ContainerDependency::builder()
                .container_name(&dep.container_name)
                .condition(condition)
                .build()?,
        );
    }

    if let Some(ref lp) = cs.linux_parameters {
        builder = builder.linux_parameters(
            aws_sdk_ecs::types::LinuxParameters::builder()
                .capabilities(
                    aws_sdk_ecs::types::KernelCapabilities::builder()
                        .set_drop(Some(lp.capabilities_drop.clone()))
                        .build(),
                )
                .build(),
        );
    }

    for (container_path, mp) in &cs.mount_points {
        builder = builder.mount_points(
            aws_sdk_ecs::types::MountPoint::builder()
                .source_volume(mp.source_volume())
                .container_path(container_path)
                .read_only(mp.read_only())
                .build(),
        );
    }

    if !cs.ports.is_empty() {
        for p in &cs.ports {
            let protocol = match p.protocol {
                PortProtocol::Tcp => aws_sdk_ecs::types::TransportProtocol::Tcp,
                PortProtocol::Udp => aws_sdk_ecs::types::TransportProtocol::Udp,
            };
            let mut pm = aws_sdk_ecs::types::PortMapping::builder()
                .container_port(p.container_port as i32)
                .protocol(protocol);
            if let Some(ref name) = p.name {
                pm = pm.name(name);
            }
            if let Some(app) = p.app_protocol {
                pm = pm.app_protocol(match app {
                    PortAppProtocol::Http => aws_sdk_ecs::types::ApplicationProtocol::Http,
                    PortAppProtocol::Http2 => aws_sdk_ecs::types::ApplicationProtocol::Http2,
                    PortAppProtocol::Grpc => aws_sdk_ecs::types::ApplicationProtocol::Grpc,
                });
            }
            builder = builder.port_mappings(pm.build());
        }
    } else if cs.port > 0 {
        builder = builder.port_mappings(
            aws_sdk_ecs::types::PortMapping::builder()
                .container_port(cs.port as i32)
                .protocol(aws_sdk_ecs::types::TransportProtocol::Tcp)
                .build(),
        );
    }

    for (k, v) in &cs.env {
        builder = builder.environment(
            aws_sdk_ecs::types::KeyValuePair::builder()
                .name(k)
                .value(v)
                .build(),
        );
    }

    for (k, v) in &cs.secrets {
        builder = builder.secrets(
            aws_sdk_ecs::types::Secret::builder()
                .name(k)
                .value_from(v)
                .build()?,
        );
    }

    if let Some(ref log_group) = cs.log_group {
        builder = builder.log_configuration(
            aws_sdk_ecs::types::LogConfiguration::builder()
                .log_driver(aws_sdk_ecs::types::LogDriver::Awslogs)
                .options("awslogs-group", log_group.as_str())
                .options("awslogs-region", region)
                .options("awslogs-stream-prefix", service_name)
                .build()?,
        );
    }

    Ok(builder.build())
}

pub async fn run(
    config: &aws_config::SdkConfig,
    file: &str,
    overrides: &[String],
    wait: bool,
) -> Result<()> {
    let content = crate::loader::load(file).await?;
    run_from_string(config, &content, overrides, wait).await
}

/// Apply from a YAML string (used by clone).
pub async fn run_from_string(
    config: &aws_config::SdkConfig,
    content: &str,
    overrides: &[String],
    wait: bool,
) -> Result<()> {
    let mut yaml_value: serde_yaml::Value =
        serde_yaml::from_str(content).context("failed to parse YAML")?;

    // Apply --set overrides
    for entry in overrides {
        let (key, value) = entry.split_once('=').context(format!(
            "invalid --set format '{}': expected KEY=VALUE",
            entry
        ))?;
        set_yaml_field(&mut yaml_value, key, value)?;
    }

    let spec: ServiceSpec =
        serde_yaml::from_value(yaml_value).context("failed to parse spec after overrides")?;
    spec.validate()?;

    let ecs = EcsClient::new(config);
    let cluster = &spec.metadata.cluster;
    let service_name = &spec.metadata.name;
    let container_name = spec.spec.container_name.as_deref().unwrap_or("app");
    let family = service_name.to_string();

    // 1. Register task definition
    eprintln!("📋 Registering task definition...");

    let region = config.region().map(|r| r.as_ref()).unwrap_or("us-east-1");

    let mut task_def_req = ecs
        .register_task_definition()
        .family(&family)
        .cpu(&spec.spec.cpu)
        .memory(&spec.spec.memory)
        .network_mode(aws_sdk_ecs::types::NetworkMode::Awsvpc)
        .requires_compatibilities(aws_sdk_ecs::types::Compatibility::Fargate)
        .runtime_platform(
            aws_sdk_ecs::types::RuntimePlatform::builder()
                .cpu_architecture(spec.spec.arch.as_str().into())
                .operating_system_family(aws_sdk_ecs::types::OsFamily::Linux)
                .build(),
        );

    if let Some(ref containers) = spec.spec.containers {
        // Multi-container mode
        for cs in containers {
            let cd = build_container_def(cs, service_name, region)?;
            task_def_req = task_def_req.container_definitions(cd);
        }
    } else {
        // Single-container mode (backward-compatible)
        let cs = ContainerSpec {
            name: container_name.to_string(),
            image: spec.spec.image.clone(),
            essential: true,
            port: spec.spec.port,
            ports: Vec::new(),
            command: spec.spec.command.clone(),
            entry_point: None,
            env: spec.spec.env.clone(),
            secrets: spec.spec.secrets.clone(),
            log_group: spec.spec.log_group.clone(),
            user: None,
            readonly_root_filesystem: false,
            depends_on: Vec::new(),
            linux_parameters: None,
            mount_points: std::collections::BTreeMap::new(),
        };
        let cd = build_container_def(&cs, service_name, region)?;
        task_def_req = task_def_req.container_definitions(cd);
    }

    if !spec.spec.volumes.is_empty() {
        for vol in &spec.spec.volumes {
            let mut vb = aws_sdk_ecs::types::Volume::builder().name(&vol.name);
            if let Some(ref efs) = vol.efs {
                let mut eb = aws_sdk_ecs::types::EfsVolumeConfiguration::builder()
                    .file_system_id(&efs.file_system_id);
                if let Some(ref rd) = efs.root_directory {
                    eb = eb.root_directory(rd);
                }
                if let Some(te) = efs.transit_encryption {
                    eb = eb.transit_encryption(te.as_str().into());
                }
                if efs.access_point_id.is_some() || efs.iam.is_some() {
                    let mut ab = aws_sdk_ecs::types::EfsAuthorizationConfig::builder();
                    if let Some(ref ap) = efs.access_point_id {
                        ab = ab.access_point_id(ap);
                    }
                    if let Some(iam) = efs.iam {
                        ab = ab.iam(iam.as_str().into());
                    }
                    eb = eb.authorization_config(ab.build());
                }
                vb = vb.efs_volume_configuration(eb.build()?);
            }
            task_def_req = task_def_req.volumes(vb.build());
        }
    }

    if let Some(ref role) = spec.spec.execution_role_arn {
        task_def_req = task_def_req.execution_role_arn(role);
    }
    if let Some(ref role) = spec.spec.task_role_arn {
        task_def_req = task_def_req.task_role_arn(role);
    }

    let task_def_resp = task_def_req
        .send()
        .await
        .context("RegisterTaskDefinition failed")?;
    let task_def_arn = task_def_resp
        .task_definition()
        .and_then(|td| td.task_definition_arn())
        .context("no task definition ARN")?;
    eprintln!("  ✓ {task_def_arn}");

    // 2. Check if service exists
    let service_exists = ecs
        .describe_services()
        .cluster(cluster)
        .services(service_name)
        .send()
        .await
        .map(|r| {
            r.services()
                .first()
                .map(|s| s.status().unwrap_or_default() == "ACTIVE")
                .unwrap_or(false)
        })
        .unwrap_or(false);

    if service_exists {
        // 3a. Update service
        eprintln!("🔄 Updating service {service_name}...");
        let mut update = ecs
            .update_service()
            .cluster(cluster)
            .service(service_name)
            .task_definition(task_def_arn)
            .desired_count(spec.spec.desired_count)
            .enable_execute_command(spec.spec.exec_enabled);

        if spec.spec.capacity == "FARGATE_SPOT" {
            update = update.capacity_provider_strategy(
                aws_sdk_ecs::types::CapacityProviderStrategyItem::builder()
                    .capacity_provider("FARGATE_SPOT")
                    .weight(1)
                    .build()?,
            );
        }

        update.send().await.context("UpdateService failed")?;
        eprintln!("  ✓ Service updated, deploying...");
    } else {
        // 3b. Create service
        eprintln!("➕ Creating service {service_name}...");

        let subnets = spec.spec.subnets.as_deref().unwrap_or_default();
        let sgs = spec.spec.security_groups.as_deref().unwrap_or_default();

        let assign_ip = if spec.spec.assign_public_ip {
            aws_sdk_ecs::types::AssignPublicIp::Enabled
        } else {
            aws_sdk_ecs::types::AssignPublicIp::Disabled
        };

        let net_config = aws_sdk_ecs::types::NetworkConfiguration::builder()
            .awsvpc_configuration(
                aws_sdk_ecs::types::AwsVpcConfiguration::builder()
                    .set_subnets(Some(subnets.iter().map(|s| s.to_string()).collect()))
                    .set_security_groups(Some(sgs.iter().map(|s| s.to_string()).collect()))
                    .assign_public_ip(assign_ip)
                    .build()?,
            )
            .build();

        let mut create = ecs
            .create_service()
            .cluster(cluster)
            .service_name(service_name)
            .task_definition(task_def_arn)
            .desired_count(spec.spec.desired_count)
            .launch_type(aws_sdk_ecs::types::LaunchType::Fargate)
            .network_configuration(net_config)
            .enable_execute_command(spec.spec.exec_enabled);

        if spec.spec.capacity == "FARGATE_SPOT" {
            // Must clear launch_type when using capacity provider
            create = create.set_launch_type(None).capacity_provider_strategy(
                aws_sdk_ecs::types::CapacityProviderStrategyItem::builder()
                    .capacity_provider("FARGATE_SPOT")
                    .weight(1)
                    .build()?,
            );
        }

        create.send().await.context("CreateService failed")?;
        eprintln!("  ✓ Service created");
    }

    // 4. Register alias
    let mut cfg = crate::config::Config::load()?;
    let alias_target = format!("{cluster}/{service_name}");
    if !cfg.aliases.values().any(|v| v == &alias_target) {
        cfg.aliases
            .insert(service_name.clone(), alias_target.clone());
        cfg.save()?;
        eprintln!("  ✓ Alias '{service_name}' → {alias_target}");
    }

    eprintln!("✓ Applied {service_name}");

    if wait {
        eprintln!("⏳ Waiting for deployment to stabilize...");
        wait_for_stable(&ecs, cluster, service_name).await?;
        eprintln!("✓ Deployment stable");
    }

    Ok(())
}

pub async fn wait_for_stable(ecs: &EcsClient, cluster: &str, service: &str) -> Result<()> {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;

        let resp = ecs
            .describe_services()
            .cluster(cluster)
            .services(service)
            .send()
            .await
            .context("DescribeServices failed")?;

        let svc = resp.services().first().context("service not found")?;
        let deployments = svc.deployments();

        if deployments.len() == 1 {
            let d = &deployments[0];
            let running = d.running_count();
            let desired = d.desired_count();
            // Only consider stable when running == desired AND desired > 0
            // (desired == 0 means scale-down — wait for rolloutState instead)
            if running == desired && desired > 0 {
                eprint!("\r  ✅ {running}/{desired} tasks running                    ");
                eprintln!();
                return Ok(());
            }
            if desired == 0
                && d.rollout_state() == Some(&aws_sdk_ecs::types::DeploymentRolloutState::Completed)
            {
                eprint!("\r  ✅ scaled to 0 (deployment complete)                    ");
                eprintln!();
                return Ok(());
            }
            eprint!("\r  🚀 {running}/{desired} tasks running");
        } else {
            let primary = deployments
                .iter()
                .find(|d| d.status().unwrap_or_default() == "PRIMARY");
            let old_count: i32 = deployments
                .iter()
                .filter(|d| d.status().unwrap_or_default() != "PRIMARY")
                .map(|d| d.running_count())
                .sum();
            if let Some(d) = primary {
                if d.running_count() == d.desired_count() && old_count == 0 {
                    eprint!(
                        "\r  ✅ {}/{} tasks running                    ",
                        d.running_count(),
                        d.desired_count()
                    );
                    eprintln!();
                    return Ok(());
                }
                eprint!(
                    "\r  🔄 new: {}/{} running, draining {} old task(s)...",
                    d.running_count(),
                    d.desired_count(),
                    old_count
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_yaml() -> &'static str {
        r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: test-app
  cluster: test-cluster
spec:
  image: nginx:latest
  cpu: "256"
  memory: "512"
"#
    }

    #[test]
    fn test_parse_minimal_spec() {
        let spec: ServiceSpec = serde_yaml::from_str(minimal_yaml()).unwrap();
        assert_eq!(spec.metadata.name, "test-app");
        assert_eq!(spec.metadata.cluster, "test-cluster");
        assert_eq!(spec.spec.arch, "X86_64");
        assert_eq!(spec.spec.capacity, "FARGATE");
        assert_eq!(spec.spec.desired_count, 1);
    }

    #[test]
    fn test_validate_valid_spec() {
        let spec: ServiceSpec = serde_yaml::from_str(minimal_yaml()).unwrap();
        assert!(spec.validate().is_ok());
    }

    #[test]
    fn test_validate_invalid_cpu() {
        let yaml = minimal_yaml().replace("\"256\"", "\"123\"");
        let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
        assert!(spec.validate().is_err());
    }

    #[test]
    fn test_validate_invalid_memory_for_cpu() {
        let yaml = minimal_yaml().replace("\"512\"", "\"8192\"");
        let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
        assert!(spec.validate().is_err());
    }

    #[test]
    fn test_validate_invalid_arch() {
        let yaml = minimal_yaml().replace("cpu: \"256\"", "cpu: \"256\"\n  arch: MIPS");
        let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
        assert!(spec.validate().is_err());
    }

    #[test]
    fn test_set_yaml_field_string() {
        let mut val: serde_yaml::Value = serde_yaml::from_str(minimal_yaml()).unwrap();
        set_yaml_field(&mut val, "metadata.name", "new-name").unwrap();
        let spec: ServiceSpec = serde_yaml::from_value(val).unwrap();
        assert_eq!(spec.metadata.name, "new-name");
    }

    #[test]
    fn test_set_yaml_field_number_stays_string() {
        // cpu is a string field that holds a number
        let mut val: serde_yaml::Value = serde_yaml::from_str(minimal_yaml()).unwrap();
        set_yaml_field(&mut val, "spec.cpu", "512").unwrap();
        let spec: ServiceSpec = serde_yaml::from_value(val).unwrap();
        assert_eq!(spec.spec.cpu, "512");
    }

    #[test]
    fn test_set_yaml_field_bool() {
        let mut val: serde_yaml::Value = serde_yaml::from_str(minimal_yaml()).unwrap();
        set_yaml_field(&mut val, "spec.execEnabled", "true").unwrap();
        let spec: ServiceSpec = serde_yaml::from_value(val).unwrap();
        assert!(spec.spec.exec_enabled);
    }
}

#[test]
fn test_parse_multi_container_spec() {
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: multi-app
  cluster: test-cluster
spec:
  cpu: "512"
  memory: "1024"
  capacity: FARGATE_SPOT
  containers:
    - name: app
      image: nginx:latest
      essential: true
      port: 80
    - name: sidecar
      image: envoy:latest
      essential: false
      port: 9901
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    assert_eq!(spec.spec.containers.as_ref().unwrap().len(), 2);
    assert_eq!(spec.spec.containers.as_ref().unwrap()[0].name, "app");
    assert!(spec.spec.containers.as_ref().unwrap()[0].essential);
    assert!(!spec.spec.containers.as_ref().unwrap()[1].essential);
    assert!(spec.validate().is_ok());
}

/// Mirrors the shape a tailscale-sidecar-fronted service actually needs: an
/// init container that chowns a shared volume and must finish (SUCCESS) before
/// the non-root app container starts, plus root-vs-non-root user overrides,
/// readonly rootfs, and dropped capabilities on the app container.
#[test]
fn test_parse_sidecar_spec_with_depends_on_and_volumes() {
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: sidecar-app
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  volumes:
    - name: workspace
  containers:
    - name: init-perms
      image: app:latest
      essential: false
      user: "0"
      entryPoint: ["/bin/sh", "-c"]
      command: ["chown 1000:1000 /workspace"]
      mountPoints:
        /workspace: workspace
    - name: app
      image: app:latest
      essential: true
      user: "1000"
      readonlyRootFilesystem: true
      dependsOn:
        - containerName: init-perms
          condition: SUCCESS
      linuxParameters:
        capabilitiesDrop: ["ALL"]
      mountPoints:
        /workspace: workspace
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    assert!(spec.validate().is_ok());

    let containers = spec.spec.containers.as_ref().unwrap();
    assert_eq!(spec.spec.volumes.len(), 1);
    assert_eq!(spec.spec.volumes[0].name, "workspace");

    let init = &containers[0];
    assert_eq!(init.user.as_deref(), Some("0"));
    assert_eq!(
        init.entry_point.as_ref().unwrap(),
        &vec!["/bin/sh".to_string(), "-c".to_string()]
    );
    assert_eq!(
        init.mount_points.get("/workspace").unwrap().source_volume(),
        "workspace"
    );
    assert!(!init.mount_points.get("/workspace").unwrap().read_only());

    let app = &containers[1];
    assert_eq!(app.user.as_deref(), Some("1000"));
    assert!(app.readonly_root_filesystem);
    assert_eq!(app.depends_on.len(), 1);
    assert_eq!(app.depends_on[0].container_name, "init-perms");
    assert_eq!(app.depends_on[0].condition, DependsOnCondition::Success);
    assert_eq!(
        app.linux_parameters.as_ref().unwrap().capabilities_drop,
        vec!["ALL".to_string()]
    );
}

#[test]
fn test_backward_compatible_single_container_still_parses() {
    // The single-container path must keep working unchanged: none of the new
    // fields are required, and an old spec with none of them present must still
    // parse and validate exactly as before.
    let spec: ServiceSpec = serde_yaml::from_str(
        r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: test-app
  cluster: test-cluster
spec:
  image: nginx:latest
  cpu: "256"
  memory: "512"
"#,
    )
    .unwrap();
    assert!(spec.spec.containers.is_none());
    assert!(spec.spec.volumes.is_empty());
    assert!(spec.validate().is_ok());
}

#[test]
fn test_validate_rejects_success_condition_on_essential_target() {
    // The restriction binds the target of dependsOn (the container being
    // waited on), not the container declaring dependsOn -- confirmed against
    // AWS's actual reported error text ("A dependency container with SUCCESS
    // or COMPLETE condition cannot be an essential container"), not just the
    // docs page's ambiguous wording.
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: sidecar-app
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  containers:
    - name: app
      image: app:latest
      essential: true
      dependsOn:
        - containerName: envoy
          condition: SUCCESS
    - name: envoy
      image: envoy:latest
      essential: true
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("envoy"), "error was: {err}");
    assert!(err.contains("essential"), "error was: {err}");
}

#[test]
fn test_validate_accepts_success_condition_on_nonessential_target() {
    // The motivating shape: an essential app container waits for a
    // non-essential init container to SUCCEED. This must stay legal --
    // it's the exact case this PR exists to support.
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: sidecar-app
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  containers:
    - name: app
      image: app:latest
      essential: true
      dependsOn:
        - containerName: init-perms
          condition: SUCCESS
    - name: init-perms
      image: app:latest
      essential: false
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    assert!(spec.validate().is_ok());
}

#[test]
fn test_validate_rejects_duplicate_container_names() {
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: dup-app
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  containers:
    - name: app
      image: one:latest
    - name: app
      image: two:latest
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("app"), "error was: {err}");
}

#[test]
fn test_validate_rejects_empty_containers_list() {
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: empty-app
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  containers: []
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    assert!(spec.validate().is_err());
}

#[test]
fn test_validate_rejects_no_essential_container() {
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: all-nonessential
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  containers:
    - name: a
      image: a:latest
      essential: false
    - name: b
      image: b:latest
      essential: false
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("essential"), "error was: {err}");
}

#[test]
fn test_validate_rejects_duplicate_volume_names() {
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: dup-volume
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  volumes:
    - name: data
    - name: data
  containers:
    - name: app
      image: app:latest
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("data"), "error was: {err}");
}

#[test]
fn test_validate_self_dependency_reported_over_essential_target() {
    // A container that is essential:true, depends on itself, with condition
    // SUCCESS, hits two rules at once: self-dependency (always wrong) and
    // essential-target (wrong only because the target happens to be itself,
    // which is essential:true here). Self-reference must be reported --
    // "set essential: false" would be actively wrong advice for a
    // self-dependency, since making the container non-essential does not
    // make depending on itself valid.
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: self-dep
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  containers:
    - name: app
      image: app:latest
      essential: true
      dependsOn:
        - containerName: app
          condition: SUCCESS
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("itself"), "error was: {err}");
    assert!(
        !err.contains("essential: true"),
        "reported the essential-target error instead of self-dependency: {err}"
    );
}

#[test]
fn test_unknown_condition_now_fails_at_parse_not_validate() {
    // With condition typed as an enum, an unknown value is refused by serde
    // before validate() ever runs. The error names the field and the bad
    // value, which is what mattered about the old validate()-level check.
    let yaml = sidecar_yaml_with(
        "dependsOn:\n        - containerName: init-perms\n          condition: BOGUS",
    );
    let err = serde_yaml::from_str::<ServiceSpec>(&yaml)
        .unwrap_err()
        .to_string();
    assert!(err.contains("BOGUS"), "error was: {err}");
}

#[test]
fn test_validate_rejects_unknown_capability() {
    let yaml = sidecar_yaml_with("linuxParameters:\n        capabilitiesDrop: [\"SYS_ADM\"]");
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("SYS_ADM"), "error was: {err}");
}

#[test]
fn test_validate_accepts_known_capabilities() {
    let yaml =
        sidecar_yaml_with("linuxParameters:\n        capabilitiesDrop: [\"ALL\", \"SYS_ADMIN\"]");
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    assert!(spec.validate().is_ok());
}

#[test]
fn test_validate_detects_dependency_cycle() {
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: cyclic
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  containers:
    - name: a
      image: a:latest
      essential: true
      dependsOn:
        - containerName: b
          condition: START
    - name: b
      image: b:latest
      essential: false
      dependsOn:
        - containerName: a
          condition: START
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("cycle"), "error was: {err}");
    // Assert the actual loop, not just that some letter appears -- a bare
    // contains("a") is satisfied by the word "any" in the error text.
    assert!(err.contains("a -> b -> a"), "error was: {err}");
}

#[test]
fn test_validate_accepts_diamond_dependency_without_cycle() {
    // Two containers both waiting on the same init container is a DAG, not a
    // cycle -- a naive "visited" check would wrongly reject this.
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: diamond
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  containers:
    - name: init
      image: init:latest
      essential: false
    - name: a
      image: a:latest
      essential: true
      dependsOn:
        - containerName: init
          condition: SUCCESS
    - name: b
      image: b:latest
      essential: true
      dependsOn:
        - containerName: init
          condition: SUCCESS
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    assert!(spec.validate().is_ok());
}

#[test]
fn test_mount_point_read_only_forms_parse() {
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: mounts
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  volumes:
    - name: workspace
    - name: config
  containers:
    - name: app
      image: app:latest
      essential: true
      mountPoints:
        /workspace: workspace
        /config:
          sourceVolume: config
          readOnly: true
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    assert!(spec.validate().is_ok());
    let app = &spec.spec.containers.as_ref().unwrap()[0];
    let ws = app.mount_points.get("/workspace").unwrap();
    assert_eq!(ws.source_volume(), "workspace");
    assert!(!ws.read_only(), "shorthand form must default to read-write");
    let cfg = app.mount_points.get("/config").unwrap();
    assert_eq!(cfg.source_volume(), "config");
    assert!(cfg.read_only());
}

#[test]
fn test_efs_volume_parses_and_validates() {
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: efs-app
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  volumes:
    - name: shared
      efs:
        fileSystemId: fs-0123456789abcdef0
        rootDirectory: /data
        transitEncryption: ENABLED
  containers:
    - name: app
      image: app:latest
      essential: true
      mountPoints:
        /data: shared
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    assert!(spec.validate().is_ok());
    let efs = spec.spec.volumes[0].efs.as_ref().unwrap();
    assert_eq!(efs.file_system_id, "fs-0123456789abcdef0");
    assert_eq!(efs.root_directory.as_deref(), Some("/data"));
}

#[test]
fn test_misspelled_read_only_is_rejected_not_silently_ignored() {
    // The whole point of DetailedMountPoint being a named struct with
    // deny_unknown_fields: an untagged inline struct variant routes unknown
    // keys to __ignore, so `readonly` (wrong case) would parse as
    // read_only: false and register a WRITABLE mount while reporting success.
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: typo
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  volumes:
    - name: config
  containers:
    - name: app
      image: app:latest
      essential: true
      mountPoints:
        /config:
          sourceVolume: config
          readonly: true
"#;
    assert!(
        serde_yaml::from_str::<ServiceSpec>(yaml).is_err(),
        "a misspelled readOnly must not silently produce a writable mount"
    );
}

#[test]
fn test_validate_accepts_real_diamond() {
    // A genuine diamond: `d` has TWO children. Every prior cycle test had at
    // most one child per node, so the DFS's (node, child_index) frame plus
    // manual path Vec -- the part most likely to desynchronise -- had no
    // coverage at all. This exercises path bookkeeping across the completion
    // of one child's subtree before the next is entered.
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: diamond
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  containers:
    - name: a
      image: a:latest
      essential: false
    - name: b
      image: b:latest
      essential: false
      dependsOn:
        - containerName: a
          condition: SUCCESS
    - name: c
      image: c:latest
      essential: false
      dependsOn:
        - containerName: a
          condition: SUCCESS
    - name: d
      image: d:latest
      essential: true
      dependsOn:
        - containerName: b
          condition: SUCCESS
        - containerName: c
          condition: SUCCESS
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    assert!(
        spec.validate().is_ok(),
        "a diamond is a DAG, not a cycle: {:?}",
        spec.validate().unwrap_err()
    );
}

#[test]
fn test_cycle_report_excludes_non_cycle_prefix() {
    // r -> a -> b -> c -> a. The reported cycle must be a -> b -> c -> a,
    // without the r prefix that merely leads into it.
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: tailed-cycle
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  containers:
    - name: r
      image: r:latest
      essential: true
      dependsOn:
        - containerName: a
          condition: START
    - name: a
      image: a:latest
      essential: false
      dependsOn:
        - containerName: b
          condition: START
    - name: b
      image: b:latest
      essential: false
      dependsOn:
        - containerName: c
          condition: START
    - name: c
      image: c:latest
      essential: false
      dependsOn:
        - containerName: a
          condition: START
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(
        err.contains("a -> b -> c -> a"),
        "cycle should be reported exactly, without the r prefix: {err}"
    );
}

#[test]
fn test_validate_rejects_efs_iam_without_transit_encryption() {
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: efs-iam
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  volumes:
    - name: shared
      efs:
        fileSystemId: fs-0123456789abcdef0
        iam: ENABLED
  containers:
    - name: app
      image: app:latest
      essential: true
      mountPoints:
        /data: shared
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("transitEncryption"), "error was: {err}");
}

#[test]
fn test_validate_rejects_access_point_with_root_directory() {
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: efs-ap
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  volumes:
    - name: shared
      efs:
        fileSystemId: fs-0123456789abcdef0
        accessPointId: fsap-0123456789abcdef0
        rootDirectory: /data
  containers:
    - name: app
      image: app:latest
      essential: true
      mountPoints:
        /data: shared
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("accessPointId"), "error was: {err}");
}

#[test]
fn test_validate_rejects_efs_volume_in_single_container_mode() {
    // Single-container mode has no mountPoints field, so an EFS volume there
    // would be attached to the task definition and mounted nowhere.
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: efs-flat
  cluster: test-cluster
spec:
  image: app:latest
  cpu: "1024"
  memory: "2048"
  volumes:
    - name: shared
      efs:
        fileSystemId: fs-0123456789abcdef0
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("mounted nowhere"), "error was: {err}");
}

#[test]
fn test_validate_rejects_spec_level_fields_alongside_containers() {
    // Silently ignoring these is how a migration from single-container mode
    // loses every environment variable: add containers[], leave spec.env in
    // place, apply succeeds, variables gone.
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: migrating
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  env:
    API_KEY: shh
  containers:
    - name: app
      image: app:latest
      essential: true
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("env"), "error was: {err}");
    assert!(err.contains("spec.containers"), "error was: {err}");
}

#[test]
fn test_validate_accepts_containers_without_spec_level_fields() {
    let yaml = r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: clean
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  containers:
    - name: app
      image: app:latest
      essential: true
      env:
        API_KEY: shh
"#;
    let spec: ServiceSpec = serde_yaml::from_str(yaml).unwrap();
    assert!(spec.validate().is_ok());
}

#[cfg(test)]
fn sidecar_yaml_with(extra_container_field: &str) -> String {
    format!(
        r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: sidecar-app
  cluster: test-cluster
spec:
  cpu: "1024"
  memory: "2048"
  volumes:
    - name: workspace
  containers:
    - name: init-perms
      image: app:latest
      essential: false
      mountPoints:
        /workspace: workspace
    - name: app
      image: app:latest
      essential: true
      {extra}
"#,
        extra = extra_container_field
    )
}

#[test]
fn test_validate_rejects_healthy_condition() {
    let yaml = sidecar_yaml_with(
        "dependsOn:\n        - containerName: init-perms\n          condition: HEALTHY",
    );
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("HEALTHY"), "error was: {err}");
    assert!(err.contains("healthCheck"), "error was: {err}");
}

#[test]
fn test_validate_rejects_depends_on_unknown_container() {
    let yaml = sidecar_yaml_with(
        "dependsOn:\n        - containerName: does-not-exist\n          condition: SUCCESS",
    );
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("does-not-exist"), "error was: {err}");
}

#[test]
fn test_validate_rejects_depends_on_self() {
    let yaml =
        sidecar_yaml_with("dependsOn:\n        - containerName: app\n          condition: SUCCESS");
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    // This case is also essential:true depending on itself with SUCCESS,
    // which would also trip the essential-target check. Asserting the
    // message pins down that it fails for self-reference specifically (which
    // is now checked first) rather than passing for an unrelated reason --
    // a bare is_err() would not catch the check-ordering bug this exact case
    // exposed during review (the essential-target error fired first and
    // told the user to "set essential: false", which does not fix a
    // self-dependency).
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("itself"), "error was: {err}");
}

#[test]
fn test_validate_rejects_mount_point_unknown_volume() {
    let yaml = sidecar_yaml_with("mountPoints:\n        /data: not-a-real-volume");
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("not-a-real-volume"), "error was: {err}");
}

#[test]
fn test_validate_accepts_valid_depends_on_and_mount_points() {
    let yaml = sidecar_yaml_with(
        "dependsOn:\n        - containerName: init-perms\n          condition: SUCCESS\n      mountPoints:\n        /workspace: workspace",
    );
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    assert!(spec.validate().is_ok());
}

#[cfg(test)]
fn ports_yaml(ports_block: &str) -> String {
    format!(
        r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: ports-app
  cluster: test-cluster
spec:
  cpu: "512"
  memory: "1024"
  containers:
    - name: app
      image: app:latest
      {ports_block}
"#
    )
}

#[test]
fn test_ports_register_every_mapping_with_name_protocol_and_app_protocol() {
    let yaml = ports_yaml(
        "ports:\n        - containerPort: 8080\n          name: http\n          appProtocol: HTTP\n        - containerPort: 9090\n          name: metrics\n        - containerPort: 5353\n          protocol: UDP",
    );
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    spec.validate().unwrap();

    let cs = &spec.spec.containers.as_ref().unwrap()[0];
    let cd = build_container_def(cs, "ports-app", "us-east-1").unwrap();
    let pms = cd.port_mappings();
    assert_eq!(pms.len(), 3);

    assert_eq!(pms[0].container_port(), Some(8080));
    assert_eq!(pms[0].name(), Some("http"));
    assert_eq!(
        pms[0].app_protocol(),
        Some(&aws_sdk_ecs::types::ApplicationProtocol::Http)
    );
    assert_eq!(
        pms[0].protocol(),
        Some(&aws_sdk_ecs::types::TransportProtocol::Tcp)
    );

    assert_eq!(pms[1].container_port(), Some(9090));
    assert_eq!(pms[1].name(), Some("metrics"));
    assert_eq!(pms[1].app_protocol(), None);

    assert_eq!(pms[2].container_port(), Some(5353));
    assert_eq!(pms[2].name(), None);
    assert_eq!(
        pms[2].protocol(),
        Some(&aws_sdk_ecs::types::TransportProtocol::Udp)
    );
}

#[test]
fn test_port_shorthand_still_registers_one_tcp_mapping() {
    let yaml = ports_yaml("port: 8080");
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    spec.validate().unwrap();
    let cs = &spec.spec.containers.as_ref().unwrap()[0];
    let cd = build_container_def(cs, "ports-app", "us-east-1").unwrap();
    let pms = cd.port_mappings();
    assert_eq!(pms.len(), 1);
    assert_eq!(pms[0].container_port(), Some(8080));
    assert_eq!(pms[0].name(), None);
    assert_eq!(
        pms[0].protocol(),
        Some(&aws_sdk_ecs::types::TransportProtocol::Tcp)
    );
}

#[test]
fn test_ports_accept_lowercase_protocol_spellings() {
    let yaml = ports_yaml(
        "ports:\n        - containerPort: 5353\n          protocol: udp\n        - containerPort: 8081\n          protocol: tcp\n          appProtocol: grpc",
    );
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    let ports = &spec.spec.containers.as_ref().unwrap()[0].ports;
    assert_eq!(ports[0].protocol, PortProtocol::Udp);
    assert_eq!(ports[1].protocol, PortProtocol::Tcp);
    assert_eq!(ports[1].app_protocol, Some(PortAppProtocol::Grpc));
    spec.validate().unwrap();
}

#[test]
fn test_validate_rejects_app_protocol_on_a_udp_port() {
    // Both spellings of the protocol, and a different appProtocol each time.
    for (proto, app) in [("UDP", "GRPC"), ("udp", "http"), ("UDP", "HTTP2")] {
        let yaml = ports_yaml(&format!(
            "ports:\n        - containerPort: 5354\n          protocol: {proto}\n          appProtocol: {app}"
        ));
        let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
        let err = spec.validate().unwrap_err().to_string();
        assert!(
            err.contains("appProtocol on a UDP mapping") && err.contains("5354"),
            "{proto}+{app}: error was: {err}"
        );
    }
}

#[test]
fn test_validate_accepts_app_protocol_on_tcp_ports() {
    // Explicit TCP and the TCP default both take an appProtocol.
    let yaml = ports_yaml(
        "ports:\n        - containerPort: 8080\n          appProtocol: HTTP\n        - containerPort: 8081\n          protocol: TCP\n          appProtocol: HTTP2\n        - containerPort: 8082\n          appProtocol: GRPC",
    );
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    spec.validate().unwrap();
}

#[test]
fn test_ports_rejects_unknown_protocol() {
    // ECS silently treats an unrecognised protocol as tcp, so this must fail
    // at parse time rather than register the wrong mapping.
    let yaml = ports_yaml("ports:\n        - containerPort: 80\n          protocol: SCTP");
    assert!(serde_yaml::from_str::<ServiceSpec>(&yaml).is_err());
}

#[test]
fn test_ports_rejects_host_port_field() {
    let yaml = ports_yaml("ports:\n        - containerPort: 80\n          hostPort: 80");
    assert!(serde_yaml::from_str::<ServiceSpec>(&yaml).is_err());
}

#[test]
fn test_validate_rejects_port_and_ports_together() {
    let yaml = ports_yaml("port: 80\n      ports:\n        - containerPort: 8080");
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("both port and ports"), "error was: {err}");
}

#[test]
fn test_validate_rejects_container_port_zero_in_ports() {
    let yaml = ports_yaml("ports:\n        - containerPort: 0");
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("containerPort 0"), "error was: {err}");
}

#[test]
fn test_validate_rejects_same_container_port_with_two_protocols() {
    let yaml = ports_yaml(
        "ports:\n        - containerPort: 53\n        - containerPort: 53\n          protocol: UDP",
    );
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("more than once"), "error was: {err}");
}

#[test]
fn test_validate_rejects_invalid_port_names() {
    for bad in ["HTTP", "-http", "has space", "dot.ted", ""] {
        let yaml = ports_yaml(&format!(
            "ports:\n        - containerPort: 80\n          name: \"{bad}\""
        ));
        let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
        let err = spec.validate().unwrap_err().to_string();
        assert!(
            err.contains("invalid name"),
            "name {bad:?}: error was: {err}"
        );
    }
    let too_long = "a".repeat(65);
    let yaml = ports_yaml(&format!(
        "ports:\n        - containerPort: 80\n          name: {too_long}"
    ));
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    assert!(
        spec.validate().is_err(),
        "65-character name must be rejected"
    );
}

#[test]
fn test_validate_accepts_boundary_port_names() {
    for good in ["h", "_x", "a-b_c9", &"a".repeat(64)] {
        let yaml = ports_yaml(&format!(
            "ports:\n        - containerPort: 80\n          name: {good}"
        ));
        let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
        spec.validate()
            .unwrap_or_else(|e| panic!("name {good:?} should be accepted: {e}"));
    }
}

#[cfg(test)]
fn two_container_yaml(app_ports: &str, proxy_ports: &str) -> String {
    format!(
        r#"
apiVersion: ecsctl/v1
kind: Service
metadata:
  name: shared-net
  cluster: test-cluster
spec:
  cpu: "512"
  memory: "1024"
  containers:
    - name: app
      image: app:latest
      {app_ports}
    - name: proxy
      image: proxy:latest
      {proxy_ports}
"#
    )
}

#[test]
fn test_validate_rejects_same_tcp_port_in_two_containers() {
    let yaml = two_container_yaml(
        "ports:\n        - containerPort: 8080",
        "ports:\n        - containerPort: 8080",
    );
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(
        err.contains("'app'") && err.contains("'proxy'") && err.contains("TCP port 8080"),
        "error was: {err}"
    );
}

#[test]
fn test_validate_rejects_same_udp_port_in_two_containers() {
    let yaml = two_container_yaml(
        "ports:\n        - containerPort: 5353\n          protocol: UDP",
        "ports:\n        - containerPort: 5353\n          protocol: udp",
    );
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    let err = spec.validate().unwrap_err().to_string();
    assert!(err.contains("UDP port 5353"), "error was: {err}");
}

#[test]
fn test_validate_counts_the_port_shorthand_as_tcp() {
    // port: N in one container against ports[] in another, and port against port.
    let yaml = two_container_yaml("port: 8080", "ports:\n        - containerPort: 8080");
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    assert!(spec.validate().is_err());

    let yaml = two_container_yaml("port: 8080", "port: 8080");
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    assert!(spec.validate().is_err());
}

#[test]
fn test_validate_allows_same_number_with_different_protocols_across_containers() {
    let yaml = two_container_yaml(
        "ports:\n        - containerPort: 53",
        "ports:\n        - containerPort: 53\n          protocol: UDP",
    );
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    spec.validate().expect("TCP and UDP sockets do not collide");

    // The shorthand is TCP, so it does not collide with a UDP mapping either.
    let yaml = two_container_yaml(
        "port: 53",
        "ports:\n        - containerPort: 53\n          protocol: UDP",
    );
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    spec.validate().unwrap();
}

#[test]
fn test_validate_allows_distinct_ports_across_containers() {
    let yaml = two_container_yaml(
        "ports:\n        - containerPort: 8080\n        - containerPort: 9090",
        "ports:\n        - containerPort: 9901",
    );
    let spec: ServiceSpec = serde_yaml::from_str(&yaml).unwrap();
    spec.validate().unwrap();
}
