//! Remote GPU edits reuse the authenticated SSH master. Each operation
//! is scoped to its original socket and carries only GPU settings.
use super::{HANDSHAKE_BYTES, Options, read_reply};
use crate::settings_tui::gpus;
use quip_runtime::{RuntimePaths, SettingsStamp, SettingsStore, capacity::host::GpuChoice};
use quip_tui::settings::{
    Applied, Draft, GpuAvailability, GpuCapacity, GpuDraft, GpuEstimate, GpuFuture,
    GpuInventoryView, GpuOpen, GpuRow, SaveFuture, Session, Snapshot,
};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{io::AsyncWriteExt, time::timeout};

const RECORD: &str = "QUIP_GPU_1 ";
const UNAVAILABLE: &str =
    "Remote GPU controls unavailable. Check the connection and update both hosts.";
const UNCERTAIN: &str = "Could not confirm the save. Reopen /model to check the remote GPU limits.";
const STALE: &str = "Remote settings changed. Reopen /model to load the latest GPU limits.";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Packet {
    gpu_allocation_v1: Operation,
    socket: PathBuf,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case", tag = "action")]
enum Operation {
    Read,
    Preview {
        stamp: SettingsStamp,
        choice: GpuChoice,
    },
    Save {
        stamp: SettingsStamp,
        choice: GpuChoice,
    },
}

#[derive(Serialize, Deserialize)]
struct Row {
    uuid: String,
    label: String,
    description: String,
    memory_total_mib: Option<u64>,
    available: Availability,
}

#[derive(Serialize, Deserialize)]
enum Availability {
    Eligible,
    Missing,
    Ineligible(String),
}

#[derive(Serialize, Deserialize)]
struct Inventory {
    model: String,
    stamp: SettingsStamp,
    choice: GpuChoice,
    rows: Vec<Row>,
    active: Option<Vec<String>>,
    pending: Option<String>,
    error: Option<String>,
    hardware_probe: String,
    estimate: String,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Open(Box<Inventory>),
    Estimate(String),
    Saved,
    Refused(String),
}

pub(super) async fn serve(paths: &RuntimePaths, packet: Packet) -> super::Result<()> {
    let reply = apply(paths, packet, gpus::inventory, gpus::validate)
        .await
        .unwrap_or_else(Reply::Refused);
    let text = serde_json::to_string(&reply)?;
    if text.len() + RECORD.len() + 1 > HANDSHAKE_BYTES {
        return Err("Remote GPU inventory is too large.".into());
    }
    println!("{RECORD}{text}");
    Ok(())
}

// The socket identifies the state directory. Each SSH command resolves
// its own config directory, which must still belong to that same daemon.
fn require_binding(paths: &RuntimePaths) -> Result<(), String> {
    use quip_runtime::binding::{self, BindingCheck};
    if binding::check(paths) == BindingCheck::Bound {
        Ok(())
    } else {
        Err("Open /model with the remote daemon’s state and config directories.".into())
    }
}

async fn apply(
    paths: &RuntimePaths,
    packet: Packet,
    inventory: fn(RuntimePaths, quip_runtime::Settings) -> Option<GpuFuture>,
    validate: impl AsyncFn(&RuntimePaths, &quip_runtime::Settings) -> Result<(), String>,
) -> Result<Reply, String> {
    if paths.is_remote() || packet.socket != paths.socket() {
        return Err(UNAVAILABLE.into());
    }
    require_binding(paths)?;
    let store = SettingsStore::open(&paths.config).map_err(|_| UNAVAILABLE)?;
    let current = store.load().map_err(|_| UNAVAILABLE)?;
    let mut settings = current.settings;
    let model = settings
        .execution
        .managed_model()
        .ok_or(UNAVAILABLE)?
        .to_owned();
    let operation = packet.gpu_allocation_v1;
    if let Operation::Save { stamp, choice } | Operation::Preview { stamp, choice } = &operation {
        if stamp != &current.stamp {
            return Err(STALE.into());
        }
        choice.validate()?;
    }
    let read = inventory(paths.clone(), settings.clone()).ok_or(UNAVAILABLE)?;
    if let Operation::Save { stamp, choice } = operation {
        settings.capacity.gpus = choice;
        validate(paths, &settings).await?;
        require_binding(paths)?;
        // The daemon watches this one live key. Compare the stamp again
        // under the settings lock, after checking the current inventory.
        store
            .update(&stamp, settings)
            .map_err(|error| match error {
                quip_runtime::SettingsError::Conflict => STALE,
                _ => UNCERTAIN,
            })?;
        return Ok(Reply::Saved);
    }
    let view = read.await?;
    require_binding(paths)?;
    if let Operation::Preview { choice, .. } = operation {
        return Ok(Reply::Estimate(
            (view.capacity)(&gpus::from_choice(&choice), &model).note,
        ));
    }
    let choice = settings.capacity.gpus;
    let estimate = (view.capacity)(&gpus::from_choice(&choice), &model).note;
    let rows = view
        .rows
        .into_iter()
        .map(|row| Row {
            uuid: row.uuid,
            label: row.label,
            description: row.description,
            memory_total_mib: row.memory_total_mib,
            available: match row.availability {
                GpuAvailability::Eligible => Availability::Eligible,
                GpuAvailability::Missing => Availability::Missing,
                GpuAvailability::Ineligible(reason) => Availability::Ineligible(reason),
            },
        })
        .collect();
    Ok(Reply::Open(Box::new(Inventory {
        model,
        stamp: current.stamp,
        choice,
        rows,
        active: view.active,
        pending: view.pending,
        error: view.error,
        hardware_probe: view.hardware_probe,
        estimate,
    })))
}

struct Link {
    options: Options,
    control: PathBuf,
    socket: PathBuf,
}

pub(super) fn host(options: Options, control: PathBuf, socket: PathBuf) -> Arc<GpuOpen> {
    let link = Arc::new(Link {
        options,
        control,
        socket,
    });
    Arc::new(move || {
        let link = link.clone();
        Box::pin(async move {
            match link.request(Operation::Read).await? {
                Reply::Open(inventory) => Ok(inventory.snapshot(link)),
                _ => Err(UNAVAILABLE.into()),
            }
        })
    })
}

impl Link {
    async fn request(&self, operation: Operation) -> Result<Reply, String> {
        transmit(
            self.options.bootstrap(&self.control),
            self.socket.clone(),
            operation,
        )
        .await
    }
}

async fn transmit(
    mut command: tokio::process::Command,
    socket: PathBuf,
    operation: Operation,
) -> Result<Reply, String> {
    let failed = if matches!(operation, Operation::Save { .. }) {
        UNCERTAIN
    } else {
        UNAVAILABLE
    };
    let bytes = serde_json::to_vec(&Packet {
        gpu_allocation_v1: operation,
        socket,
    })
    .map_err(|_| UNAVAILABLE)?;
    if bytes.len() > HANDSHAKE_BYTES {
        return Err("Too many GPU settings to send.".into());
    }
    // No login fallback or automatic retry, especially after a lost
    // save acknowledgement. Both pipes are bounded and banners ignored.
    let exchange = async {
        let mut ssh = command.spawn().ok()?;
        let mut input = ssh.stdin.take()?;
        let output = ssh.stdout.take()?;
        let errors = ssh.stderr.take()?;
        let send = async move {
            input.write_all(&bytes).await?;
            drop(input);
            Ok(())
        };
        let ((), out, _, status) =
            tokio::try_join!(send, read_reply(output), read_reply(errors), ssh.wait()).ok()?;
        if !status.success() {
            return None;
        }
        parse(&out)
    };
    match timeout(Duration::from_secs(20), exchange)
        .await
        .ok()
        .flatten()
    {
        Some(Reply::Refused(error)) => Err(clean(error)),
        Some(reply) => Ok(reply),
        None => Err(failed.into()),
    }
}

fn parse(out: &[u8]) -> Option<Reply> {
    let record = std::str::from_utf8(out)
        .ok()?
        .lines()
        .last()?
        .strip_prefix(RECORD)?;
    serde_json::from_str(record).ok()
}

fn clean(mut value: String) -> String {
    value.retain(|c| !c.is_control());
    value
}

struct Editor {
    link: Arc<Link>,
    stamp: SettingsStamp,
    view: Mutex<Option<GpuInventoryView>>,
}

impl Inventory {
    fn snapshot(self, link: Arc<Link>) -> Snapshot {
        let draft = Draft {
            model_alias: Some(clean(self.model)),
            gpus: Some(gpus::from_choice(&self.choice)),
            ..Default::default()
        };
        let rows = self
            .rows
            .into_iter()
            .map(|row| GpuRow {
                uuid: row.uuid,
                label: clean(row.label),
                description: clean(row.description),
                memory_total_mib: row.memory_total_mib,
                availability: match row.available {
                    Availability::Eligible => GpuAvailability::Eligible,
                    Availability::Missing => GpuAvailability::Missing,
                    Availability::Ineligible(reason) => GpuAvailability::Ineligible(clean(reason)),
                },
            })
            .collect();
        let note = clean(self.estimate);
        let view = GpuInventoryView {
            rows,
            active: self
                .active
                .map(|labels| labels.into_iter().map(clean).collect()),
            pending: self.pending.map(clean),
            error: self.error.map(clean),
            hardware_probe: clean(self.hardware_probe),
            capacity: Box::new(move |_, _| GpuCapacity { note: note.clone() }),
        };
        Snapshot {
            session: Arc::new(Editor {
                link,
                stamp: self.stamp,
                view: Mutex::new(Some(view)),
            }),
            draft,
            models: vec![],
            theme_paths: vec![],
            max_instances: None,
            instance_report: None,
            memory: None,
            hardware_probe: None,
            overview: Default::default(),
            preferences: Default::default(),
        }
    }
}

impl Session for Editor {
    fn gpus(&self) -> Option<GpuFuture> {
        let view = self.view.lock().ok()?.take()?;
        Some(Box::pin(async move { Ok(view) }))
    }

    fn validate(&self, draft: &Draft) -> Result<(), String> {
        gpus::choice(draft.gpus.as_ref().ok_or(UNAVAILABLE)?)
            .validate()
            .map_err(str::to_owned)
    }

    fn estimate_gpus(&self, draft: &GpuDraft) -> Option<GpuEstimate> {
        let link = self.link.clone();
        let stamp = self.stamp.clone();
        let choice = gpus::choice(draft);
        Some(Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(180)).await;
            let note = match link.request(Operation::Preview { stamp, choice }).await {
                Ok(Reply::Estimate(note)) => clean(note),
                Err(message) => message,
                _ => UNAVAILABLE.into(),
            };
            GpuCapacity { note }
        }))
    }

    fn save(self: Arc<Self>, draft: Option<Draft>) -> SaveFuture {
        Box::pin(async move {
            let draft = draft.and_then(|draft| draft.gpus).ok_or(UNAVAILABLE)?;
            let choice = gpus::choice(&draft);
            choice.validate()?;
            let result = self
                .link
                .request(Operation::Save {
                    stamp: self.stamp.clone(),
                    choice,
                })
                .await?;
            if !matches!(result, Reply::Saved) {
                return Err(UNCERTAIN.into());
            }
            Ok(Applied {
                message: "Remote GPU limits saved. Active answers can finish before the switch."
                    .into(),
                profile: None,
                retry: None,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_runtime::{ExecutionSettings, Settings};

    const GPU: &str = "GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591";

    fn read(_: RuntimePaths, _: Settings) -> Option<GpuFuture> {
        Some(Box::pin(async {
            Ok(GpuInventoryView {
                rows: vec![GpuRow {
                    uuid: GPU.into(),
                    label: "GPU 0".into(),
                    description: "Test card".into(),
                    memory_total_mib: Some(24564),
                    availability: GpuAvailability::Eligible,
                }],
                active: None,
                pending: None,
                error: None,
                hardware_probe: "not measured".into(),
                capacity: Box::new(|draft, _| GpuCapacity {
                    note: match draft {
                        GpuDraft::All => "2 × 256K",
                        _ => "1 × 128K",
                    }
                    .into(),
                }),
            })
        }))
    }

    async fn validate(_: &RuntimePaths, settings: &Settings) -> Result<(), String> {
        if settings.capacity.gpus.percent(GPU) < 50 {
            return Err("too small".into());
        }
        Ok(())
    }

    #[tokio::test]
    async fn connected_slider_edits_only_the_matching_remote_revision() {
        let (_root, paths) = crate::fake_daemon::paths();
        drop(quip_runtime::StateGuard::acquire(&paths).unwrap());
        let store = SettingsStore::open(&paths.config).unwrap();
        let saved = store
            .initialize(Settings {
                execution: ExecutionSettings::ManagedLlamaCpp(Default::default()),
                auto_update: false,
                ..Default::default()
            })
            .unwrap();
        let packet = |operation| Packet {
            gpu_allocation_v1: operation,
            socket: paths.socket(),
        };
        let payload = serde_json::to_vec(&packet(Operation::Read)).unwrap();
        assert!(serde_json::from_slice::<super::super::Selection>(&payload).is_err());
        let opened = apply(
            &paths,
            serde_json::from_slice(&payload).unwrap(),
            read,
            validate,
        )
        .await
        .unwrap();
        let record = format!(
            "Welcome\n{RECORD}{}\n",
            serde_json::to_string(&opened).unwrap()
        );
        let Reply::Open(opened) = parse(record.as_bytes()).unwrap() else {
            panic!()
        };
        assert_eq!(opened.estimate, "2 × 256K");
        assert_eq!(opened.rows[0].uuid, GPU);
        assert_eq!(opened.stamp, saved.stamp);
        let stamp = &opened.stamp;
        let limits = |percent| GpuChoice::budgets([(GPU.to_owned(), percent)].into());
        let save = |percent| {
            packet(Operation::Save {
                stamp: stamp.clone(),
                choice: limits(percent),
            })
        };
        let preview = packet(Operation::Preview {
            stamp: stamp.clone(),
            choice: limits(75),
        });
        assert!(
            matches!(apply(&paths, preview, read, validate).await, Ok(Reply::Estimate(note)) if note == "1 × 128K")
        );
        assert!(
            matches!(apply(&paths, save(25), read, validate).await, Err(error) if error == "too small")
        );
        let mut other = save(75);
        other.socket = paths.config.join("other.sock");
        assert!(apply(&paths, other, read, validate).await.is_err());
        assert_eq!(store.load().unwrap().stamp, *stamp);
        assert!(matches!(
            apply(&paths, save(75), read, validate).await,
            Ok(Reply::Saved)
        ));
        assert!(
            matches!(apply(&paths, save(85), read, validate).await, Err(error) if error == STALE)
        );
        let mut expected = saved.settings;
        expected.revision += 1;
        expected.capacity.gpus = limits(75);
        assert_eq!(store.load().unwrap().settings, expected);
        assert!(!paths.database().exists());
    }

    #[tokio::test]
    async fn remote_sliders_require_the_bound_config_even_with_a_matching_socket_and_stamp() {
        let (root, paths) = crate::fake_daemon::paths();
        drop(quip_runtime::StateGuard::acquire(&paths).unwrap());
        // Resolve both sockets after the state directory exists. On macOS
        // /tmp is a symlink and a newly created path now canonicalizes.
        let paths = RuntimePaths::new(paths.state, paths.config).unwrap();
        let other = RuntimePaths::new(paths.state.clone(), root.path().join("other")).unwrap();
        assert_eq!(paths.socket(), other.socket());
        let settings = Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(Default::default()),
            ..Default::default()
        };
        let store = SettingsStore::open(&paths.config).unwrap();
        let saved = store.initialize(settings.clone()).unwrap();
        let unrelated = SettingsStore::open(&other.config).unwrap();
        assert_eq!(unrelated.initialize(settings).unwrap().stamp, saved.stamp);
        let packet = |operation| Packet {
            gpu_allocation_v1: operation,
            socket: paths.socket(),
        };
        let save = || {
            packet(Operation::Save {
                stamp: saved.stamp.clone(),
                choice: GpuChoice::budgets([(GPU.to_owned(), 75)].into()),
            })
        };
        assert!(apply(&other, save(), read, validate).await.is_err());
        assert!(
            apply(&other, packet(Operation::Read), read, validate)
                .await
                .is_err()
        );
        assert_eq!(unrelated.load().unwrap().stamp, saved.stamp);

        // The binding may also change during the driver check.
        async fn unbind(paths: &RuntimePaths, _: &Settings) -> Result<(), String> {
            std::fs::remove_file(paths.state.join("binding.json")).unwrap();
            Ok(())
        }
        assert!(apply(&paths, save(), read, unbind).await.is_err());
        assert!(!paths.state.join("binding.json").exists());
        assert_eq!(store.load().unwrap().stamp, saved.stamp);
    }

    #[test]
    fn gpu_operations_cannot_supply_a_chat_or_an_unrelated_setting() {
        let open = r#"{"gpu_allocation_v1":{"action":"read"},"socket":"/tmp/remote"}"#;
        assert!(serde_json::from_str::<Packet>(open).is_ok());
        for extra in [r#""chat":"x""#, r#""new":true"#, r#""model":"x""#] {
            assert!(serde_json::from_str::<Packet>(&format!("{{{extra},{}", &open[1..])).is_err());
        }
        assert!(parse(b"QUIP_CONNECT_1 {}").is_none());
        assert!(parse(b"QUIP_GPU_1 \"Saved\"\nextra").is_none());
        assert!(!clean("a\u{1b}[Hb\n".into()).chars().any(char::is_control));
    }
}

#[cfg(test)]
mod channel_tests {
    use super::*;
    use std::process::Stdio;
    use tokio::process::Command;

    #[tokio::test]
    async fn remote_save_requires_a_complete_acknowledgement_and_never_retries() {
        let root = tempfile::tempdir().unwrap();
        let calls = root.path().join("calls");
        let socket = root.path().join("daemon.sock");
        let channel = |reply: &str, exit: &str| {
            let mut command = Command::new("/bin/sh");
            command
                .args([
                    "-c",
                    r#"cat >> "$1"; echo >> "$1"; printf 'banner\n%s\n' "$2"; exit "$3""#,
                    "fixture",
                ])
                .arg(&calls)
                .arg(reply)
                .arg(exit)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            command
        };
        let save = || Operation::Save {
            stamp: SettingsStamp {
                revision: 13,
                digest: "test".into(),
            },
            choice: GpuChoice::All,
        };
        let ok = r#"QUIP_GPU_1 "Saved""#;
        for (reply, exit) in [("", "0"), (ok, "255"), ("QUIP_GPU_1 {", "0")] {
            assert!(
                matches!(transmit(channel(reply,exit),socket.clone(),save()).await, Err(error) if error==UNCERTAIN)
            );
        }
        assert!(matches!(
            transmit(channel(ok, "0"), socket.clone(), save()).await,
            Ok(Reply::Saved)
        ));
        let bytes = std::fs::read_to_string(&calls).unwrap();
        assert_eq!(bytes.lines().count(), 4);
        for line in bytes.lines() {
            let packet = serde_json::from_str::<Packet>(line).unwrap();
            assert_eq!(packet.socket, socket);
            assert!(matches!(
                packet.gpu_allocation_v1,
                Operation::Save {
                    choice: GpuChoice::All,
                    ..
                }
            ));
        }
    }
}
