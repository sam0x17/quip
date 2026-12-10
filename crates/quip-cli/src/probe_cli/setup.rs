//! The probe `quip setup` runs once the daemon it activated runs, and the
//! offer to remove pins earlier setups wrote (design section 7.1).
//!
//! Setup measures only when the profile has no matching measurement or
//! `--reprobe` asks, so an identical rerun sends nothing to the daemon it
//! kept. Nothing here fails setup: a probe that cannot start, is cancelled
//! or fails leaves the conservative limit, and setup says how to measure
//! later.

use super::*;

/// What setup's flags ask of the probe.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SetupProbe {
    /// `--skip-probe`.
    pub(crate) skip: bool,
    /// `--reprobe`: measure even when a measurement matches.
    pub(crate) reprobe: bool,
}

/// How setup's capacity step ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetupCapacity {
    /// `quip engine stop` stopped the engine, so no probe ran; setup's last
    /// line says how to start and measure it.
    Inhibited,
    /// No managed engine to measure.
    Unmanaged,
    /// A matching measurement applies, so no probe ran.
    Measured,
    /// `--skip-probe`.
    Skipped,
    /// The probe did not start, or setup stopped waiting for it.
    NotRun,
    /// A probe ran and ended, as its lines said.
    Ended,
}

/// Measure after setup's activation, as `choice` asks, writing to `output`.
/// `connect` reaches the daemon only when a probe runs. An interrupt while
/// it connects starts no probe; once the probe starts, the first interrupt
/// cancels it alone and the second stops waiting for it.
pub(crate) async fn measure_after_setup<C, F>(
    connect: impl FnOnce() -> F,
    view: Option<&CapacityView>,
    inhibited: bool,
    choice: SetupProbe,
    output: &mut Output,
    clock: impl Clock,
    mut interrupts: impl Interrupts,
) -> io::Result<SetupCapacity>
where
    C: CapacityClient,
    F: Future<Output = Result<C>>,
{
    if inhibited {
        return Ok(SetupCapacity::Inhibited);
    }
    let Some(view) = view.filter(|view| view.managed()) else {
        return Ok(SetupCapacity::Unmanaged);
    };
    if !choice.reprobe && matches!(view.lookup, ReceiptLookup::Matched(_)) {
        output.plain(&format!(
            "Context: {}. Run `quip probe` to measure again.",
            view.ceiling()
        ))?;
        return Ok(SetupCapacity::Measured);
    }
    let later = format!(
        "Quip uses {} until this hardware is measured; run `quip probe` to measure it.",
        view.ceiling()
    );
    if choice.skip {
        output.plain(&format!("Skipped the capacity probe. {later}"))?;
        return Ok(SetupCapacity::Skipped);
    }
    let connected = tokio::select! {
        biased;
        connected = connect() => connected,
        () = interrupts.next() => {
            output.plain(&format!("Interrupted; no capacity probe started. {later}"))?;
            return Ok(SetupCapacity::NotRun);
        }
    };
    let mut client = match connected {
        Ok(client) => client,
        Err(error) => {
            output.plain(&format!(
                "The capacity probe did not start: {error}. {later}"
            ))?;
            return Ok(SetupCapacity::NotRun);
        }
    };
    let args = ProbeArgs {
        when_idle: true,
        setup: true,
        ..ProbeArgs::default()
    };
    match follow_command(&mut client, &args, output, clock, interrupts).await {
        Ok(Some(status)) => {
            let run = status.run.as_ref();
            let phase = run.map_or(CapacityPhase::Unknown, |run| run.phase);
            if !matches!(
                phase,
                CapacityPhase::Applied | CapacityPhase::Proposed | CapacityPhase::Deferred
            ) {
                let kept = status.current.as_ref().map_or_else(
                    || view.ceiling(),
                    |current| {
                        format!(
                            "{} tokens ({})",
                            grouped(current.context_tokens),
                            current.reason
                        )
                    },
                );
                output.plain(&format!(
                    "Quip keeps {kept} until this hardware is measured; run `quip probe` to \
                     measure it."
                ))?;
            }
            if let Some(proposal) = run.and_then(|run| run.proposal.as_deref()) {
                output.plain(proposal)?;
            }
            Ok(SetupCapacity::Ended)
        }
        Ok(None) => Ok(SetupCapacity::NotRun),
        // A second interrupt: the follower said the daemon still cancels.
        Err(error) if error.downcast_ref::<ProbeExit>().is_some() => Ok(SetupCapacity::NotRun),
        Err(error) => {
            output.plain(&format!("The capacity probe did not run: {error}. {later}"))?;
            Ok(SetupCapacity::NotRun)
        }
    }
}

/// The pins setup offers to remove once a measurement applies: llama.cpp's
/// `context_tokens` an earlier setup wrote or that equals the measurement,
/// and a Mac's `instances = 1` when the measurement recommends more.
pub(crate) fn setup_offer(settings: &Settings, view: &CapacityView) -> Vec<HistoricalPin> {
    if !matches!(view.lookup, ReceiptLookup::Matched(_)) {
        return Vec::new();
    }
    historical_pins(settings, &view.lookup)
        .into_iter()
        .filter(|pin| {
            !pin.line.starts_with("instances")
                || view.recommended_instances.is_some_and(|count| count > 1)
        })
        .collect()
}

/// Offer to remove `pins`: at a terminal ask, then remove them through the
/// settings transaction; otherwise print the command that does. An
/// interrupt at the question answers no, and one while a busy daemon is
/// retried stops with nothing changed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn offer_unpin<F>(
    paths: &RuntimePaths,
    pins: &[HistoricalPin],
    out: &mut dyn Write,
    terminal: bool,
    ask: impl FnOnce(&str) -> F,
    removal: &mut impl PinRemoval,
    clock: &mut impl Clock,
    interrupts: &mut impl Interrupts,
) -> Result<()>
where
    F: Future<Output = io::Result<bool>>,
{
    if pins.is_empty() {
        return Ok(());
    }
    writeln!(
        out,
        "Your settings keep values an earlier setup wrote, so the measurement cannot choose them:"
    )?;
    for pin in pins {
        writeln!(out, "  {} ({})", pin.line, pin.why)?;
    }
    if !terminal {
        writeln!(out, "Run {} to remove them.", unpin_command(false))?;
        return Ok(());
    }
    let answer = ask_unless_interrupted(ask, "Remove them now?", interrupts).await?;
    if answer.is_none() {
        // End the question's line.
        writeln!(out)?;
    }
    if answer != Some(true) {
        writeln!(out, "Kept. Run `quip probe --unpin` to remove them later.")?;
        return Ok(());
    }
    let snapshot = SettingsStore::open(&paths.config)?.load()?;
    let lookup = CapacityTarget::for_installation(&snapshot.settings, &paths.config)
        .map_or(ReceiptLookup::Missing, |target| target.lookup(&paths.state));
    apply_without_pins(
        &snapshot,
        &lookup,
        out,
        removal,
        clock,
        Duration::from_secs(UNPIN_WAIT_SECONDS),
        interrupts,
    )
    .await
}

/// `quip setup`'s capacity step after activation, at this terminal or not:
/// the probe's lines go to standard error, as setup's own do, and its
/// outcome never fails setup. `interrupts` hears every press from before the
/// probe starts to the end of the pin offer.
pub(crate) async fn after_setup(paths: &RuntimePaths, choice: SetupProbe, mut interrupts: CtrlC) {
    let inhibited = matches!(
        read_engine_intent(&paths.state),
        Ok(EngineIntent::Inhibited)
    );
    let settings = load_settings(paths).ok();
    let view = settings
        .as_ref()
        .and_then(|settings| CapacityView::read(settings, &paths.state, &paths.config));
    let terminal = io::stderr().is_terminal();
    let mut output = Output {
        draw_spinner: terminal,
        ..Output::to(
            if terminal {
                Mode::Terminal
            } else {
                Mode::Lines
            },
            Box::new(io::stderr()),
        )
    };
    let measured = measure_after_setup(
        || async { connect(paths).await.map(DaemonCapacity) },
        view.as_ref(),
        inhibited,
        choice,
        &mut output,
        SystemClock,
        &mut interrupts,
    )
    .await;
    match measured {
        Ok(SetupCapacity::Measured | SetupCapacity::Ended) => {}
        Ok(_) => return,
        Err(error) => {
            eprintln!("Notice: could not show the probe: {error}");
            return;
        }
    }
    // The measurement the probe applied, read again.
    let Ok(settings) = load_settings(paths) else {
        return;
    };
    let Some(view) = CapacityView::read(&settings, &paths.state, &paths.config) else {
        return;
    };
    let pins = setup_offer(&settings, &view);
    let terminal = io::stdin().is_terminal() && io::stderr().is_terminal();
    if let Err(error) = offer_unpin(
        paths,
        &pins,
        &mut io::stderr(),
        terminal,
        confirm_aside,
        &mut SettingsTransaction(paths.clone()),
        &mut SystemClock,
        &mut interrupts,
    )
    .await
        && error.downcast_ref::<ProbeExit>().is_none()
    {
        eprintln!(
            "Notice: the pins were not removed: {}. Run `quip probe --unpin` to try again.",
            crate::terminal_safe(&error.to_string())
        );
    }
}
