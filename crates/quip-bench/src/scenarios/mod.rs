//! The terminal scenarios of `quip-perf smoke` and `quip-perf run`
//! (performance design 4.6.3, 4.6.4, 4.9 and 4.13): attach (B1), keystrokes
//! (B2), streamed glyphs (B2s), idle footprint and CPU (B3, B3a, B3c)
//! and agent mail's wake (`mail.wake_claim`).
//!
//! A [`Plan`] lists [`Case`]s by fixture. Cases run on a [`Bench`]: a copy of
//! the fixture's state, the fake backend and the real `quip` daemon. A case
//! that runs turns changes its copy, so the next case gets a new one
//! ([`Group::benches`]). Every terminal case starts `quip` on a new
//! pseudo-terminal and waits for screen predicates ([`crate::screen`]).
//! Latencies run from a spawn, key write or completed delta write to the
//! arrival of the output after which the predicate held. The mail case
//! talks to the daemon's socket instead (`mail.rs`). `quip-perf live`
//! ([`live`]) runs its turns over the socket on a bench whose daemon talks to
//! a real engine through the recording proxy.
//!
//! A full run also runs the [`allocation`] pass, which measures what a
//! client allocates to attach and render (B4, B4a, B4t) on fixtures whose
//! histories grow.
//!
//! Besides its measurements each case reports a `check.<case>` count: the
//! predicates that timed out, terminals that were not restored, clients that
//! exited badly and turns that did not finish. Checks are deterministic, so
//! they gate in smoke runs too, where timings are only recorded.

pub mod allocation;
mod attach;
mod bench;
mod idle;
mod keys;
pub mod live;
mod mail;
mod polling;
mod stream;
mod timing;
mod traced;

pub use allocation::{ALLOCATION, Allocation};
pub use bench::{Auth, Bench, BenchOptions, Engine, TuiMode, Upstream, file_label, log_tail};
pub use mail::WAKE_CLAIM_BOUND_MS;
pub use traced::Traced;

use crate::{
    Error,
    fixtures::FixtureCache,
    guard::Guard,
    hostinfo,
    report::{
        self, Backend, Measurement, Mode, Pty, Report, build_info::file_sha256, redact::Redactor,
    },
    synth::Profile,
};
use quip_test_support::pty::{Replies, Size, Spawn, Terminal};
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

/// The name `--only` selects the traced pass by.
pub const TRACED: &str = "trace";

/// How long a predicate may take before its sample counts as a timeout.
pub const PREDICATE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long setup that is not measured may take, such as loading the
/// picker before keys are typed into it.
pub const SETUP_TIMEOUT: Duration = Duration::from_secs(60);
/// The terminal size of every gated scenario.
pub const SIZE: Size = Size::new(120, 40);
/// The small terminal of the informational variants.
pub const NARROW: Size = Size::new(40, 12);
/// The plan's budgets (section 3 of the design).
pub const ATTACH_BUDGET_MS: f64 = 500.0;
pub const KEYSTROKE_BUDGET_MS: f64 = 50.0;
pub const IDLE_BUDGET_MIB: f64 = 150.0;

/// What a case does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `quip resume <target>` until the tail marker and the editor show.
    ResumeDirect,
    /// Direct attach alongside idle refreshes on sixteen other connections.
    ResumeUnderLoad,
    /// `quip continue` in the project directory, until the target's marker
    /// shows.
    Continue,
    /// `quip resume` until the picker shows its title and its first chat,
    /// selected (the newest in the picker's order).
    PickerOpen,
    /// In the open picker, the target's name typed, then Enter until the
    /// target's marker shows.
    PickerSelect,
    /// `/resume <ID>` and Enter inside an attached terminal, until the
    /// other chat's marker shows; alternates between two chats.
    InTuiSwitch,
    /// Keys typed into an input, each until it is drawn.
    Keys(Keys),
    /// From a fake backend delta's last byte to its glyph on the screen.
    DeltaToScreen,
    /// The idle footprint and CPU of the daemon and terminal (B3, B3c).
    IdleFresh,
    /// The same after turns, the picker, the tree and `/session` (B3a).
    IdleAfterActivity,
    /// From user mail's acceptance to the claim of the run it starts for
    /// its finished recipient, a coordinated child of a new chat.
    WakeClaim,
}

impl Kind {
    /// Whether the case runs turns in the target chat, which push its tail
    /// marker out of view and lengthen its history.
    pub fn runs_turns(self) -> bool {
        matches!(
            self,
            Kind::Keys(Keys::StreamingText | Keys::StreamingTools)
                | Kind::DeltaToScreen
                | Kind::IdleAfterActivity
                | Kind::WakeClaim
        )
    }
}

/// Keystroke scenarios (design 4.6.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Keys {
    /// The editor of an idle chat, closed loop.
    Idle,
    /// 30 Hz bursts of 20 keys.
    Burst,
    /// While a turn streams text.
    StreamingText,
    /// While a turn calls a tool about every 2 s.
    StreamingTools,
    /// After a 1 MiB paste, at the end of the draft.
    LargeDraft,
    /// The open picker's query.
    PickerSearch,
    /// The transcript search box (Ctrl-Shift-F).
    TranscriptSearch,
}

/// One scenario.
#[derive(Clone, Debug, PartialEq)]
pub struct Case {
    /// The result ID, such as `attach.resume_direct`.
    pub id: String,
    pub kind: Kind,
    pub mode: TuiMode,
    pub size: Size,
    /// Untimed cycles before the samples (attach scenarios).
    pub warmups: usize,
    /// Attaches, keys, streamed glyphs, mail wakes or seconds of idle sampling.
    pub samples: usize,
}

impl Case {
    fn new(id: &str, kind: Kind, warmups: usize, samples: usize) -> Self {
        Self {
            id: id.into(),
            kind,
            mode: TuiMode::Fullscreen,
            size: SIZE,
            warmups,
            samples,
        }
    }

    fn regular(mut self) -> Self {
        self.mode = TuiMode::Regular;
        self
    }

    fn sized(mut self, size: Size) -> Self {
        self.size = size;
        self
    }

    /// The budget its measurement is judged against, or the bound an
    /// informational one is reported beside (`mail`).
    pub fn budget(&self) -> Option<f64> {
        match self.id.split('.').next() {
            Some("attach") => Some(ATTACH_BUDGET_MS),
            Some("keystroke") => Some(KEYSTROKE_BUDGET_MS),
            Some("rss") => Some(IDLE_BUDGET_MIB),
            Some("mail") => Some(WAKE_CLAIM_BOUND_MS),
            _ => None,
        }
    }
}

/// The cases of one fixture, in order.
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub profile: Profile,
    /// Whether the daemon gets a `HOME`; one smoke group runs without.
    pub home: bool,
    pub cases: Vec<Case>,
}

impl Group {
    /// The cases in runs that share one [`Bench`]: a fixture copy and its
    /// daemon. A case that runs turns ends its run, so every case starts on
    /// a copy as the fixture built it, with the target's tail marker in
    /// view, whatever ran before it.
    pub fn benches(&self) -> Vec<&[Case]> {
        let mut benches = Vec::new();
        let mut rest = self.cases.as_slice();
        while let Some(end) = rest.iter().position(|case| case.kind.runs_turns()) {
            let (bench, after) = rest.split_at(end + 1);
            benches.push(bench);
            rest = after;
        }
        if !rest.is_empty() {
            benches.push(rest);
        }
        benches
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub groups: Vec<Group>,
    /// The allocation pass, after the groups; `--only alloc` selects it.
    pub allocation: Option<Allocation>,
    /// The traced pass, after the allocation pass; `--only trace` selects
    /// it.
    pub traced: Option<Traced>,
}

impl Plan {
    /// CI's smoke run (design 4.13): `tail` with 5 attaches, 50 idle and 20
    /// streaming keystrokes, a 5 s idle sample, 3 mail wakes and 20 streamed
    /// glyphs. `quip continue` on a 20-session host whose daemon has no
    /// `HOME` and 3 picker opens on a 200-session host.
    pub fn smoke() -> Self {
        Self {
            groups: vec![
                Group {
                    profile: Profile::Tail,
                    home: true,
                    cases: vec![
                        Case::new("rss.idle_fresh", Kind::IdleFresh, 0, 5),
                        Case::new("attach.resume_direct", Kind::ResumeDirect, 1, 5),
                        Case::new("attach.resume_regular", Kind::ResumeDirect, 1, 2).regular(),
                        Case::new("keystroke.idle_full_window", Kind::Keys(Keys::Idle), 0, 50),
                        Case::new(
                            "keystroke.streaming_text",
                            Kind::Keys(Keys::StreamingText),
                            0,
                            20,
                        ),
                        Case::new("mail.wake_claim", Kind::WakeClaim, 1, 3),
                        Case::new("stream.delta_to_screen", Kind::DeltaToScreen, 0, 20),
                    ],
                },
                Group {
                    profile: Profile::Host(20),
                    home: false,
                    cases: vec![Case::new("attach.continue", Kind::Continue, 1, 3)],
                },
                Group {
                    profile: Profile::Host(200),
                    home: true,
                    cases: vec![Case::new("attach.picker_open", Kind::PickerOpen, 1, 3)],
                },
            ],
            allocation: None,
            traced: Some(Traced::smoke()),
        }
    }

    /// The full local run (design 3 and 4.6): every budget scenario on
    /// `long`, a 20-session host and `host-heavy`, the direct attach again on
    /// `xl`, plus the informational narrow-terminal, mail, polling and
    /// streaming cases on `long`.
    pub fn full() -> Self {
        let keys = |id: &str, keys: Keys, samples| Case::new(id, Kind::Keys(keys), 0, samples);
        Self {
            groups: vec![
                Group {
                    profile: Profile::Long,
                    home: true,
                    cases: vec![
                        Case::new("rss.idle_fresh", Kind::IdleFresh, 0, 30),
                        Case::new("attach.resume_direct", Kind::ResumeDirect, 3, 30),
                        Case::new("attach.resume_regular", Kind::ResumeDirect, 3, 30).regular(),
                        keys("keystroke.idle_full_window", Keys::Idle, 500),
                        keys("keystroke.idle_burst", Keys::Burst, 500),
                        keys("keystroke.large_draft", Keys::LargeDraft, 200),
                        keys("keystroke.transcript_search", Keys::TranscriptSearch, 100),
                        keys("keystroke.regular_mode_idle_full_window", Keys::Idle, 300).regular(),
                        Case::new("narrow.attach.resume_direct", Kind::ResumeDirect, 1, 30)
                            .sized(NARROW),
                        keys("narrow.keystroke.idle_full_window", Keys::Idle, 100).sized(NARROW),
                        keys("keystroke.streaming_text", Keys::StreamingText, 300),
                        keys("keystroke.streaming_tools", Keys::StreamingTools, 300),
                        keys(
                            "keystroke.regular_mode_streaming_tools",
                            Keys::StreamingTools,
                            300,
                        )
                        .regular(),
                        Case::new("rss.idle_after_activity", Kind::IdleAfterActivity, 0, 30),
                        Case::new("mail.wake_claim", Kind::WakeClaim, 3, 30),
                        Case::new("stream.delta_to_screen", Kind::DeltaToScreen, 0, 100),
                        Case::new("load.resume_direct", Kind::ResumeUnderLoad, 3, 30),
                    ],
                },
                Group {
                    profile: Profile::Host(20),
                    home: true,
                    cases: vec![
                        Case::new("attach.continue", Kind::Continue, 3, 30),
                        Case::new("attach.in_tui_switch", Kind::InTuiSwitch, 3, 30),
                    ],
                },
                Group {
                    profile: Profile::HostHeavy,
                    home: true,
                    cases: vec![
                        Case::new("attach.continue_deep", Kind::Continue, 3, 30),
                        Case::new("attach.picker_open", Kind::PickerOpen, 3, 30),
                        Case::new("attach.picker_select", Kind::PickerSelect, 3, 30),
                        keys("keystroke.picker_search", Keys::PickerSearch, 100),
                    ],
                },
                Group {
                    profile: Profile::Xl,
                    home: true,
                    cases: vec![Case::new(
                        "attach.resume_direct_xl",
                        Kind::ResumeDirect,
                        3,
                        30,
                    )],
                },
            ],
            allocation: Some(Allocation::full()),
            traced: Some(Traced::full()),
        }
    }

    /// The plan of `mode`.
    pub fn of(mode: Mode) -> Self {
        match mode {
            Mode::Smoke => Self::smoke(),
            _ => Self::full(),
        }
    }

    /// Only the cases whose ID equals or starts with one of `only` (followed
    /// by a `.`), and no empty groups; the allocation pass only when `only`
    /// names [`ALLOCATION`], and the traced pass only when it names
    /// [`TRACED`]. Every entry must match a case or a pass.
    pub fn only(mut self, only: &[String]) -> Result<Self, String> {
        if only.is_empty() {
            return Ok(self);
        }
        let traced = only.iter().any(|wanted| wanted == TRACED);
        let allocation = only.iter().any(|wanted| wanted == ALLOCATION);
        let only: Vec<String> = only
            .iter()
            .filter(|wanted| *wanted != TRACED || self.traced.is_none())
            .filter(|wanted| *wanted != ALLOCATION || self.allocation.is_none())
            .cloned()
            .collect();
        if !traced {
            self.traced = None;
        }
        if !allocation {
            self.allocation = None;
        }
        let only = only.as_slice();
        let selected = |id: &str| {
            only.iter()
                .any(|wanted| id == wanted || id.starts_with(&format!("{wanted}.")))
        };
        for wanted in only {
            let found = self.groups.iter().any(|group| {
                group
                    .cases
                    .iter()
                    .any(|case| case.id == *wanted || case.id.starts_with(&format!("{wanted}.")))
            });
            if !found {
                return Err(format!("no case {wanted:?} in this plan"));
            }
        }
        for group in &mut self.groups {
            group.cases.retain(|case| selected(&case.id));
        }
        self.groups.retain(|group| !group.cases.is_empty());
        Ok(self)
    }

    /// At most `samples` samples and one warm-up per case, and as many
    /// keys in the traced pass.
    pub fn at_most(mut self, samples: usize) -> Self {
        for case in self.groups.iter_mut().flat_map(|group| &mut group.cases) {
            case.samples = case.samples.min(samples.max(1));
            case.warmups = case.warmups.min(1);
        }
        if let Some(traced) = &mut self.traced {
            traced.keys = traced.keys.min(samples.max(1));
        }
        self
    }

    pub fn cases(&self) -> impl Iterator<Item = &Case> {
        self.groups.iter().flat_map(|group| &group.cases)
    }
}

/// Everything a run needs.
#[derive(Clone, Debug)]
pub struct RunOptions {
    pub mode: Mode,
    pub plan: Plan,
    pub quip_bin: PathBuf,
    /// This harness binary, for `__pty-exec`.
    pub quip_perf: PathBuf,
    /// The directory the run's own directory is created in.
    pub out: PathBuf,
    pub fixture_cache: PathBuf,
    pub profile_id: String,
    pub seed: u64,
    pub replies: Replies,
    /// The command line, for the report.
    pub command: Vec<String>,
    /// The checkout the binaries were built from, if any.
    pub checkout: Option<PathBuf>,
    /// Why the run cannot be qualified whatever the host does, such as
    /// reduced sample counts.
    pub unqualified: Vec<String>,
    /// Save every sample's screen, not only those of failures.
    pub keep_screens: bool,
}

/// A finished run.
#[derive(Debug)]
pub struct Outcome {
    pub report: Report,
    /// `<out>/<report id>`.
    pub directory: PathBuf,
    /// Why the run refused the measured binary: it changed while the run
    /// measured it. The run stopped at the first bench or case that found
    /// the change, failed `check.quip_binary` and was disqualified.
    pub refused: Option<String>,
}

/// What one case measured.
#[derive(Debug, Default)]
pub(crate) struct Collected {
    pub unit: &'static str,
    /// Samples in `unit`; `+inf` for a timeout.
    pub samples: Vec<f64>,
    /// Per-sample values reported beside the result, by name.
    pub breakdown: BTreeMap<&'static str, Vec<f64>>,
    /// Further measurements, such as `cpu.idle` beside `rss.idle_fresh`.
    pub extra: Vec<Measurement>,
    /// What went wrong, one line each; each counts against the case's check.
    pub problems: Vec<String>,
    /// Per-sample JSON lines for `samples/<case>.jsonl`.
    pub rows: Vec<serde_json::Value>,
}

impl Collected {
    fn new(unit: &'static str) -> Self {
        Self {
            unit,
            ..Self::default()
        }
    }

    pub(crate) fn problem(&mut self, message: impl Into<String>) {
        self.problems.push(message.into());
    }
}

/// Where a run keeps its files.
pub(crate) struct Recorder {
    directory: PathBuf,
    redactor: Redactor,
    /// Save the screens of samples that passed too.
    keep_screens: bool,
}

impl Recorder {
    /// Saves a passing sample's screen when the run keeps them.
    pub(crate) fn keep(&self, case: &str, sample: &str, screen: impl FnOnce() -> String) {
        if self.keep_screens {
            self.screen(case, sample, &screen());
        }
    }

    /// Saves a screen under `samples/`, named for the case and sample.
    pub(crate) fn screen(&self, case: &str, sample: &str, screen: &str) -> Option<PathBuf> {
        let path = self
            .directory
            .join("samples")
            .join(format!("{case}-{sample}.screen.txt"));
        fs::create_dir_all(path.parent()?).ok()?;
        fs::write(&path, self.redactor.text(screen)).ok()?;
        Some(path)
    }

    fn rows(&self, case: &str, rows: &[serde_json::Value]) -> Result<(), Error> {
        if rows.is_empty() {
            return Ok(());
        }
        let directory = self.directory.join("samples");
        fs::create_dir_all(&directory)?;
        let mut text = String::new();
        for row in rows {
            text.push_str(&serde_json::to_string(row)?);
            text.push('\n');
        }
        report::write_file(&directory.join(format!("{case}.jsonl")), &text)
    }
}

/// Milliseconds between two instants.
pub(crate) fn millis(from: std::time::Instant, to: std::time::Instant) -> f64 {
    to.saturating_duration_since(from).as_secs_f64() * 1e3
}

/// The median of the finite values, if any.
fn finite_median(values: &[f64]) -> Option<f64> {
    let mut finite: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
    finite.sort_by(f64::total_cmp);
    (!finite.is_empty()).then(|| crate::stats::median(&finite))
}

/// Report IDs have second precision. Only the process that created the
/// run directory can write samples, even if another run starts at once.
fn reserve_run(out: &Path, id: &str) -> Result<PathBuf, Error> {
    let directory = out.join(id);
    match fs::create_dir(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(Error::Report(format!(
                "run {id} already exists. Try again in a second or use another --out directory"
            )));
        }
        Err(error) => return Err(error.into()),
    }
    fs::create_dir(directory.join("samples"))?;
    Ok(directory)
}

/// Runs `options.plan` and writes the report into `<out>/<report id>/`.
pub fn run(options: &RunOptions) -> Result<Outcome, Error> {
    let guard = Guard::from_environment()?;
    let cache = FixtureCache::open(&options.fixture_cache, guard)?;
    let profile = match options.mode {
        Mode::Smoke => "dev",
        _ => "release",
    };
    let checkout = options
        .checkout
        .clone()
        .unwrap_or_else(|| PathBuf::from("."));
    // Before the hash, so a change while it is computed shows later.
    let stamp = Stamp::of(&options.quip_bin);
    let build = report::Build::collect(&checkout, profile, Some(&options.quip_bin));
    fs::create_dir_all(&options.out)?;
    let hardware = hostinfo::collect(&options.profile_id, &options.out);
    let mut report = Report::new(
        options.mode,
        time::OffsetDateTime::now_utc(),
        options.command.clone(),
        build,
        hardware,
    );
    let directory = reserve_run(&options.out, &report.id)?;
    let recorder = Recorder {
        directory: directory.clone(),
        redactor: Redactor::from_environment(),
        keep_screens: options.keep_screens,
    };
    describe(&mut report, options);
    if options.mode == Mode::Full {
        qualify(&mut report, options);
    }
    let Some(started_hash) = report.build.quip_binary_sha256.clone() else {
        return Err(Error::Fixture(format!(
            "cannot read {}",
            options.quip_bin.display()
        )));
    };
    let mut measured = Measured::new(&options.quip_bin, started_hash, stamp);
    let bench_options = BenchOptions {
        quip_bin: options.quip_bin.clone(),
        quip_perf: options.quip_perf.clone(),
        replies: options.replies,
        seed: options.seed,
        trace: None,
        upstream: Upstream::Fake,
    };
    let mut notes = Vec::new();
    report.results.push(calibrate(
        &options.quip_perf,
        &["__pty-exec"],
        options.replies,
        &mut notes,
    ));
    // The measured binary must stay the one hashed at the start (design
    // 4.13): the run stops at the first bench or case that finds it changed.
    let mut refused = None;
    'groups: for group in &options.plan.groups {
        eprintln!("quip-perf: {} ({} cases)", group.profile, group.cases.len());
        let benches = group.benches();
        for (index, cases) in benches.iter().enumerate() {
            if let Some(change) = measured.changed() {
                refused = Some(change);
                break 'groups;
            }
            let bench = Bench::start(&cache, group.profile, &bench_options, group.home);
            let mut bench = match bench {
                Ok(bench) => bench,
                Err(error) => {
                    // The rest of the group would fail the same way.
                    let message = format!("{}: the daemon did not start: {error}", group.profile);
                    eprintln!("quip-perf: {message}");
                    notes.push(message.clone());
                    for case in benches[index..].iter().copied().flatten() {
                        let mut collected = Collected::new("count");
                        collected.problem(message.clone());
                        record(&mut report, &recorder, case, collected)?;
                    }
                    break;
                }
            };
            let fixture = (&bench.fixture.manifest).into();
            if !report.environment.fixtures.contains(&fixture) {
                report.environment.fixtures.push(fixture);
            }
            for case in *cases {
                if let Some(change) = measured.changed() {
                    refused = Some(change);
                    break;
                }
                eprintln!("quip-perf:   {}", case.id);
                let collected = run_case(&bench, case, &recorder, &mut report);
                for problem in &collected.problems {
                    eprintln!("quip-perf:     {problem}");
                }
                record(&mut report, &recorder, case, collected)?;
            }
            bench.stop();
            let tail = bench.daemon_log_tail();
            if !tail.trim().is_empty() {
                let logs = directory.join("logs");
                fs::create_dir_all(&logs)?;
                let name = match index {
                    0 => format!("{}-daemon.txt", file_label(group.profile)),
                    _ => format!("{}-daemon-{}.txt", file_label(group.profile), index + 1),
                };
                report::write_file(&logs.join(name), &recorder.redactor.text(&tail))?;
            }
            if refused.is_some() {
                break 'groups;
            }
        }
    }
    let mut allocation_ran = false;
    if refused.is_none()
        && let Some(allocation) = &options.plan.allocation
    {
        refused = allocation::run(
            allocation,
            &cache,
            options.seed,
            &options.quip_perf,
            &recorder,
            &mut report,
            &mut measured,
        )?;
        allocation_ran = refused.is_none();
    }
    let mut traced_ran = false;
    if refused.is_none()
        && let Some(traced) = &options.plan.traced
    {
        refused = traced::run(
            traced,
            &cache,
            &bench_options,
            &directory,
            &recorder,
            &mut report,
            &mut measured,
            &mut notes,
        )?;
        traced_ran = refused.is_none();
    }
    let refused = match refused {
        Some(change) => {
            let ran: Vec<&str> = report
                .results
                .iter()
                .filter_map(|result| result.id.strip_prefix("check."))
                .collect();
            let skipped = options
                .plan
                .cases()
                .filter(|case| !ran.contains(&case.id.as_str()))
                .count();
            let mut passes = Vec::new();
            if options.plan.allocation.is_some() && !allocation_ran {
                passes.push("allocation");
            }
            if options.plan.traced.is_some() && !traced_ran {
                passes.push("traced");
            }
            let passes = match passes.as_slice() {
                [] => String::new(),
                [pass] => format!(" and the {pass} pass did not finish"),
                _ => format!(" and the {} passes did not finish", passes.join(" and ")),
            };
            Some(format!("{change}; {skipped} cases did not run{passes}"))
        }
        None => measured.changed_since_start(),
    };
    if let Some(reason) = &refused {
        eprintln!("quip-perf: refused: {reason}");
        notes.push(reason.clone());
        report.disqualify(reason.clone());
        report
            .results
            .push(check_measurement("check.quip_binary", 1));
    }
    report.notes = notes.join("\n");
    report.settle();
    if options.mode == Mode::Full
        && let Some(checkout) = &options.checkout
        && let Some(reason) =
            report::baseline::apply(&mut report, &checkout.join(report::BASELINE_DIRECTORY))?
    {
        eprintln!("quip-perf: not compared: {reason}");
    }
    let report = recorder.redactor.report(&report);
    report.write_run(&directory)?;
    let refused = refused.map(|reason| recorder.redactor.text(&reason));
    Ok(Outcome {
        report,
        directory,
        refused,
    })
}

/// What a rebuild changes about a file, read without reading the file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    length: u64,
    modified: Option<std::time::SystemTime>,
    device: u64,
    inode: u64,
}

impl Stamp {
    fn of(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::metadata(path).ok()?;
        Some(Self {
            length: metadata.len(),
            modified: metadata.modified().ok(),
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

/// The measured `quip` as hashed at the start of the run.
struct Measured {
    path: PathBuf,
    sha256: String,
    /// Its stamp when it last hashed as at the start.
    stamp: Option<Stamp>,
}

impl Measured {
    fn new(path: &Path, sha256: String, stamp: Option<Stamp>) -> Self {
        Self {
            path: path.to_owned(),
            sha256,
            stamp,
        }
    }

    /// Why the binary is no longer the one hashed at the start, if it is
    /// not. It is hashed again only when its stamp changed, so checking
    /// before every case reads it only after a rebuild.
    fn changed(&mut self) -> Option<String> {
        let stamp = Stamp::of(&self.path);
        if stamp.is_some() && stamp == self.stamp {
            return None;
        }
        let change = self.changed_since_start();
        if change.is_none() {
            self.stamp = stamp;
        }
        change
    }

    /// [`changed`](Self::changed), always hashing.
    fn changed_since_start(&self) -> Option<String> {
        let now = file_sha256(&self.path).ok();
        (now.as_deref() != Some(self.sha256.as_str())).then(|| {
            format!(
                "{} changed during the run ({} at the start, {} now)",
                self.path.display(),
                self.sha256,
                now.as_deref().unwrap_or("unreadable")
            )
        })
    }
}

/// Timed spawns of the trampoline, after one untimed.
const CALIBRATION_SPAWNS: usize = 5;
/// The trampoline's calibration program; it exits at once.
const CALIBRATION_PROGRAM: &str = "/usr/bin/true";

/// `pty.exec_calibration`: milliseconds from spawning `quip-perf __pty-exec
/// /usr/bin/true` on a pseudo-terminal to its exit (design 4.6.1). Every
/// attach's t0 includes the trampoline's session setup and exec, so the run
/// reports it; nothing subtracts it. A spawn that fails is a timeout and a
/// note.
fn calibrate(
    trampoline: &Path,
    trampoline_args: &[&str],
    replies: Replies,
    notes: &mut Vec<String>,
) -> Measurement {
    let mut samples = Vec::with_capacity(CALIBRATION_SPAWNS);
    for index in 0..=CALIBRATION_SPAWNS {
        let spawn = Spawn::new(trampoline, CALIBRATION_PROGRAM)
            .exec_args(trampoline_args)
            .size(SIZE)
            .replies(replies);
        let sample = Terminal::spawn(spawn).and_then(|mut terminal| {
            let finish = terminal.finish(attach::EXIT_LIMIT)?;
            match (finish.status, finish.exited_at) {
                (Some(status), Some(exited)) if status.success() => {
                    Ok(millis(terminal.spawned_at(), exited))
                }
                (status, _) => Err(std::io::Error::other(match status {
                    Some(status) => format!("it exited with {status}"),
                    None => format!("it did not exit within {:?}", attach::EXIT_LIMIT),
                })),
            }
        });
        match sample {
            Ok(ms) if index > 0 => samples.push(ms),
            Ok(_) => {}
            Err(error) => {
                let message = format!(
                    "pty.exec_calibration: __pty-exec {CALIBRATION_PROGRAM} failed: {error}"
                );
                eprintln!("quip-perf: {message}");
                notes.push(message);
                if index > 0 {
                    samples.push(f64::INFINITY);
                }
            }
        }
    }
    Measurement::from_samples("pty.exec_calibration", "ms", &samples, None)
}

/// The report's environment section.
fn describe(report: &mut Report, options: &RunOptions) {
    let mut keys = BTreeMap::new();
    keys.insert("search_toggle".into(), "csi-u".into());
    keys.insert("escape".into(), "csi-u".into());
    keys.insert("backspace".into(), "0x7f".into());
    keys.insert("detach".into(), "0x04".into());
    report.environment.pty = Some(Pty {
        cols: SIZE.cols,
        rows: SIZE.rows,
        term: "xterm-256color".into(),
        terminal_replies: options.replies.to_string(),
        keys,
    });
    let modes: Vec<&str> = options
        .plan
        .cases()
        .map(|case| case.mode.as_str())
        .collect();
    report.environment.tui_mode = Some(
        if modes.iter().all(|mode| *mode == "fullscreen") {
            "fullscreen"
        } else {
            "fullscreen+regular"
        }
        .into(),
    );
    report.environment.daemon = Some("foreground-isolated".into());
    let backend: Backend = crate::fake_backend::BackendConfig::default().describe();
    report.environment.backend = Some(backend);
}

/// Full mode's preconditions (design 4.12).
fn qualify(report: &mut Report, options: &RunOptions) {
    let platform = hostinfo::Platform::current();
    let reasons = hostinfo::unqualified_reasons(
        platform,
        &report.hardware,
        &hostinfo::pressure(),
        hostinfo::free_disk_bytes(&options.out),
    );
    for reason in reasons {
        report.disqualify(reason);
    }
    if report.build.quip_features_digest.is_none() {
        report.disqualify("the quip-cli feature digest is unknown (cargo tree failed)");
    }
    for reason in &options.unqualified {
        report.disqualify(reason.clone());
    }
}

fn run_case(bench: &Bench, case: &Case, recorder: &Recorder, report: &mut Report) -> Collected {
    let sampler = (!matches!(
        case.id.split('.').next(),
        Some("narrow" | "stream" | "load")
    ))
    .then(|| bench.daemon_pid())
    .flatten()
    .map(|daemon| hostinfo::ScenarioSampler::start(&[daemon]));
    let collected = match case.kind {
        Kind::ResumeDirect
        | Kind::Continue
        | Kind::PickerOpen
        | Kind::PickerSelect
        | Kind::InTuiSwitch => attach::run(bench, case, recorder),
        Kind::ResumeUnderLoad => polling::run(bench, case, recorder),
        Kind::Keys(keys) => keys::run(bench, case, keys, recorder),
        Kind::DeltaToScreen => stream::run(bench, case, recorder),
        Kind::IdleFresh | Kind::IdleAfterActivity => idle::run(bench, case, recorder, report),
        Kind::WakeClaim => mail::run(bench, case, recorder),
    };
    if let Some(sampler) = sampler {
        let conditions = sampler.stop();
        if report.mode == Mode::Full {
            for reason in conditions.unqualified_reasons() {
                report.disqualify(format!("{}: {reason}", case.id));
            }
        }
    }
    collected
}

/// A `check.*` result: `count` failures against a budget of none.
fn check_measurement(id: &str, count: usize) -> Measurement {
    Measurement::from_samples(id, "count", &[count as f64], Some(0.0))
}

/// Adds a case's measurement, extras and check to the report and writes its
/// samples.
fn record(
    report: &mut Report,
    recorder: &Recorder,
    case: &Case,
    collected: Collected,
) -> Result<(), Error> {
    if !collected.samples.is_empty() {
        let mut measurement = Measurement::from_samples(
            case.id.clone(),
            collected.unit,
            &collected.samples,
            case.budget(),
        );
        for (name, values) in &collected.breakdown {
            measurement
                .breakdown
                .insert((*name).into(), finite_median(values).map(report::tidy));
        }
        report.results.push(measurement);
    }
    report.results.extend(collected.extra);
    report.results.push(check_measurement(
        &format!("check.{}", case.id),
        collected.problems.len(),
    ));
    let mut rows = collected.rows;
    rows.extend(
        collected
            .problems
            .iter()
            .map(|problem| json!({"problem": recorder.redactor.text(problem)})),
    );
    recorder.rows(&case.id, &rows)
}

/// The run directory's report path.
pub fn report_path(directory: &Path) -> PathBuf {
    directory.join("report.json")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::MetricClass;

    #[test]
    fn two_runs_with_the_same_id_never_share_a_directory() {
        let out = tempfile::tempdir().unwrap();
        let id = report::report_id(time::OffsetDateTime::UNIX_EPOCH, "test", None);
        let start = std::sync::Barrier::new(2);
        let results = std::thread::scope(|scope| {
            let reserve = || {
                start.wait();
                reserve_run(out.path(), &id)
            };
            let first = scope.spawn(reserve);
            [reserve(), first.join().unwrap()]
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        let error = results.into_iter().find_map(Result::err).unwrap();
        assert!(matches!(error, Error::Report(message) if message.contains("already exists")));
        let run = out.path().join(&id);
        let sample = run.join("samples/check.jsonl");
        fs::write(&sample, "original").unwrap();
        assert!(matches!(
            reserve_run(out.path(), &id),
            Err(Error::Report(_))
        ));
        assert_eq!(fs::read_to_string(sample).unwrap(), "original");
        // Even an empty run might be in the middle of initialization.
        let existing = out.path().join("empty");
        fs::create_dir(&existing).unwrap();
        assert!(reserve_run(out.path(), "empty").is_err());
        assert_eq!(fs::read_dir(existing).unwrap().count(), 0);
    }

    #[test]
    fn plans_cover_the_budgets_and_select_cases() {
        let smoke = Plan::smoke();
        let ids: Vec<&str> = smoke.cases().map(|case| case.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "rss.idle_fresh",
                "attach.resume_direct",
                "attach.resume_regular",
                "keystroke.idle_full_window",
                "keystroke.streaming_text",
                "mail.wake_claim",
                "stream.delta_to_screen",
                "attach.continue",
                "attach.picker_open",
            ]
        );
        assert!(smoke.groups.iter().any(|group| !group.home));
        let full = Plan::full();
        for case in full.cases() {
            let class = MetricClass::of(&case.id);
            match case.id.split('.').next() {
                Some("narrow" | "stream" | "load") => {
                    assert_eq!(class, MetricClass::Informational, "{}", case.id)
                }
                // Reported beside agent-comms' bound, not gated.
                Some("mail") => {
                    assert_eq!(class, MetricClass::Informational, "{}", case.id);
                    assert_eq!(case.budget(), Some(WAKE_CLAIM_BOUND_MS));
                    continue;
                }
                _ => assert_eq!(class, MetricClass::Budget, "{}", case.id),
            }
            assert_eq!(case.budget().is_some(), class == MetricClass::Budget);
        }
        for id in [
            "attach.continue_deep",
            "attach.picker_select",
            "attach.in_tui_switch",
            "attach.resume_direct_xl",
            "keystroke.idle_burst",
            "keystroke.large_draft",
            "keystroke.picker_search",
            "keystroke.transcript_search",
            "keystroke.streaming_tools",
            "keystroke.regular_mode_streaming_tools",
            "rss.idle_after_activity",
            "mail.wake_claim",
            "stream.delta_to_screen",
            "load.resume_direct",
        ] {
            assert!(full.cases().any(|case| case.id == id), "{id}");
        }

        let only = Plan::full()
            .only(&["attach.picker_open".into(), "rss".into()])
            .unwrap();
        let ids: Vec<&str> = only.cases().map(|case| case.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "rss.idle_fresh",
                "rss.idle_after_activity",
                "attach.picker_open"
            ]
        );
        assert_eq!(only.groups.len(), 2);
        assert!(Plan::smoke().only(&["attach.picker".into()]).is_err());
        let few = Plan::full().at_most(2);
        assert!(
            few.cases()
                .all(|case| case.samples <= 2 && case.warmups <= 1)
        );
        assert_eq!(few.traced.map(|traced| traced.keys), Some(2));
    }

    #[test]
    fn selecting_stream_runs_only_the_informational_glyph_case() {
        for (plan, profile, samples) in [
            (Plan::smoke(), Profile::Tail, 20),
            (Plan::full(), Profile::Long, 100),
        ] {
            let selected = plan.only(&["stream".into()]).unwrap();
            assert_eq!(selected.groups.len(), 1);
            assert_eq!(selected.groups[0].profile, profile);
            let [case] = selected.groups[0].cases.as_slice() else {
                panic!("expected just the glyph case");
            };
            assert_eq!(case.id, "stream.delta_to_screen");
            assert_eq!(case.samples, samples);
            assert_eq!(case.budget(), None);
            assert!(selected.allocation.is_none() && selected.traced.is_none());
            let capped = selected.at_most(1);
            assert_eq!(capped.groups[0].cases[0].samples, 1);
        }
    }

    #[test]
    fn the_traced_pass_runs_in_both_plans_and_only_when_selected() {
        assert_eq!(Plan::smoke().traced, Some(Traced::smoke()));
        assert_eq!(Plan::full().traced, Some(Traced::full()));
        for traced in [Traced::smoke(), Traced::full()] {
            let streaming = traced.streaming.expect("a streaming fixture");
            assert!(traced.fixtures.contains(&streaming));
            let timing = traced.timing.expect("a timing fixture");
            for turns in [streaming, timing] {
                assert!(crate::fixtures::admission::runs_turns(turns), "{turns:?}");
            }
            assert!(traced.fixtures.len() >= 2, "B4i compares two fixtures");
        }
        // Smoke times its streaming turn; full mode times a turn on the
        // 900K-token active context (design Q12), apart from the attach
        // fixtures.
        assert_eq!(Traced::smoke().timing, Traced::smoke().streaming);
        assert_eq!(Traced::full().timing, Some(Profile::LongActive));
        assert!(!Traced::full().fixtures.contains(&Profile::LongActive));

        let only = Plan::smoke().only(&[TRACED.into()]).unwrap();
        assert_eq!(only.cases().count(), 0);
        assert!(only.groups.is_empty());
        assert_eq!(only.traced, Some(Traced::smoke()));
        let both = Plan::smoke().only(&[TRACED.into(), "rss".into()]).unwrap();
        assert_eq!(both.cases().count(), 1);
        assert!(both.traced.is_some());
        let without = Plan::smoke().only(&["rss".into()]).unwrap();
        assert_eq!(without.traced, None);
        // Selecting it twice, or after it was dropped, is an unknown case.
        assert!(without.only(&[TRACED.into()]).is_err());
    }

    #[test]
    fn the_allocation_pass_runs_in_full_mode_and_only_when_selected() {
        // CI's alloc_scaling test gates tail against small; smoke adds none.
        assert_eq!(Plan::smoke().allocation, None);
        assert!(Plan::smoke().only(&[ALLOCATION.into()]).is_err());
        let full = Plan::full();
        assert_eq!(full.allocation, Some(Allocation::full()));
        assert_eq!(
            Allocation::full().profiles,
            [Profile::Medium, Profile::Long, Profile::Xl]
        );

        let only = full.clone().only(&[ALLOCATION.into()]).unwrap();
        assert!(only.groups.is_empty());
        assert_eq!(only.traced, None);
        assert_eq!(only.allocation, Some(Allocation::full()));
        let passes = full
            .clone()
            .only(&[ALLOCATION.into(), TRACED.into()])
            .unwrap();
        assert!(passes.allocation.is_some() && passes.traced.is_some());
        let without = full.only(&[TRACED.into()]).unwrap();
        assert_eq!(without.allocation, None);
        assert!(without.only(&[ALLOCATION.into()]).is_err());
    }

    fn ids(cases: &[Case]) -> Vec<&str> {
        cases.iter().map(|case| case.id.as_str()).collect()
    }

    #[test]
    fn a_case_that_runs_turns_is_the_last_on_its_bench() {
        let only = Plan::full()
            .only(&["keystroke".into(), "rss".into()])
            .unwrap();
        for plan in [Plan::smoke(), Plan::full(), only] {
            for group in &plan.groups {
                let benches = group.benches();
                let flattened: Vec<&Case> = benches.iter().copied().flatten().collect();
                assert_eq!(flattened, group.cases.iter().collect::<Vec<_>>());
                for cases in &benches {
                    let (_, before) = cases.split_last().expect("no empty bench");
                    assert!(
                        before.iter().all(|case| !case.kind.runs_turns()),
                        "{:?}",
                        ids(cases)
                    );
                }
            }
        }
        let full = Plan::full();
        let long: Vec<Vec<&str>> = full.groups[0].benches().into_iter().map(ids).collect();
        assert_eq!(long.len(), 7, "{long:?}");
        assert_eq!(long[0].first(), Some(&"rss.idle_fresh"));
        assert_eq!(long[0].last(), Some(&"keystroke.streaming_text"));
        assert_eq!(long[1], ["keystroke.streaming_tools"]);
        assert_eq!(long[2], ["keystroke.regular_mode_streaming_tools"]);
        assert_eq!(long[3], ["rss.idle_after_activity"]);
        assert_eq!(long[4], ["mail.wake_claim"]);
        assert_eq!(long[5], ["stream.delta_to_screen"]);
        assert_eq!(long[6], ["load.resume_direct"]);
        // The mail and glyph cases each get a fresh fixture after the keys.
        let smoke = Plan::smoke();
        let tail: Vec<Vec<&str>> = smoke.groups[0].benches().into_iter().map(ids).collect();
        assert_eq!(tail.len(), 3, "{tail:?}");
        assert_eq!(tail[0].last(), Some(&"keystroke.streaming_text"));
        assert_eq!(tail[1], ["mail.wake_claim"]);
        assert_eq!(tail[2], ["stream.delta_to_screen"]);
        assert!(
            smoke.groups[1..]
                .iter()
                .all(|group| group.benches().len() == 1)
        );
        let turns = Case::new("t", Kind::Keys(Keys::StreamingText), 0, 1);
        let idle = Case::new("i", Kind::Keys(Keys::Idle), 0, 1);
        let group = Group {
            profile: Profile::Tail,
            home: true,
            cases: vec![idle.clone(), turns.clone(), idle.clone(), turns, idle],
        };
        let benches: Vec<Vec<&str>> = group.benches().into_iter().map(ids).collect();
        assert_eq!(benches, [vec!["i", "t"], vec!["i", "t"], vec!["i"]]);
        for (kind, turns) in [
            (Kind::Keys(Keys::StreamingText), true),
            (Kind::Keys(Keys::StreamingTools), true),
            (Kind::DeltaToScreen, true),
            (Kind::IdleAfterActivity, true),
            (Kind::WakeClaim, true),
            (Kind::IdleFresh, false),
            (Kind::Keys(Keys::LargeDraft), false),
            (Kind::InTuiSwitch, false),
            (Kind::PickerSelect, false),
        ] {
            assert_eq!(kind.runs_turns(), turns, "{kind:?}");
        }
    }

    #[test]
    fn the_trampoline_is_timed_from_spawn_to_exit() {
        let trampoline =
            quip_test_support::fixture_bin::fixture_bin("quip-test-support", "quip-pty-exec");
        let mut notes = Vec::new();
        let calibration = calibrate(&trampoline, &[], Replies::Dark, &mut notes);
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(calibration.id, "pty.exec_calibration");
        assert_eq!(calibration.unit, "ms");
        assert_eq!(calibration.n, CALIBRATION_SPAWNS as u64);
        assert_eq!(calibration.timeouts, 0);
        assert_eq!(MetricClass::of(&calibration.id), MetricClass::Informational);
        let missing = calibrate(
            Path::new("/no/such/trampoline"),
            &[],
            Replies::Dark,
            &mut notes,
        );
        assert_eq!(missing.timeouts, CALIBRATION_SPAWNS as u64);
        assert_eq!(notes.len(), CALIBRATION_SPAWNS + 1, "{notes:?}");
    }

    #[test]
    fn a_changed_binary_is_found_by_its_stamp_then_its_hash() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("quip");
        fs::write(&path, b"first build").unwrap();
        let stamp = Stamp::of(&path);
        let hash = file_sha256(&path).unwrap();
        let mut measured = Measured::new(&path, hash.clone(), stamp.clone());
        assert_eq!(measured.changed(), None);
        // The same bytes written again are the same binary.
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"first build").unwrap();
        assert_eq!(measured.changed(), None);
        // An unchanged stamp is not hashed again: same length, inode and
        // time with other bytes pass the cheap check, not the full one.
        let current = Stamp::of(&path).unwrap();
        fs::write(&path, b"other build").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(current.modified.unwrap())
            .unwrap();
        assert_eq!(Stamp::of(&path), Some(current));
        assert_eq!(measured.changed(), None);
        let change = measured.changed_since_start().expect("other bytes");
        assert!(change.contains(&hash), "{change}");
        // A rebuild with other bytes is refused, naming both hashes.
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"second build").unwrap();
        let change = measured.changed().expect("a different binary");
        assert!(change.contains(&hash), "{change}");
        assert!(change.contains(&file_sha256(&path).unwrap()), "{change}");
        fs::remove_file(&path).unwrap();
        let change = measured.changed().expect("a missing binary");
        assert!(change.ends_with("unreadable now)"), "{change}");
    }

    #[test]
    fn checks_fail_on_any_problem_in_every_mode() {
        for mode in [Mode::Smoke, Mode::Full] {
            assert_eq!(
                check_measurement("check.attach.continue", 0).judge(mode, false),
                report::Status::Pass
            );
            assert_eq!(
                check_measurement("check.attach.continue", 2).judge(mode, false),
                report::Status::Fail
            );
        }
        let timing = Measurement::from_samples(
            "attach.continue",
            "ms",
            &[f64::INFINITY],
            Some(ATTACH_BUDGET_MS),
        );
        assert_eq!(timing.judge(Mode::Smoke, true), report::Status::Info);
    }
}
