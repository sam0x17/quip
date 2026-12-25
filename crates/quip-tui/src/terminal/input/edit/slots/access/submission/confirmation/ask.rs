//! One fresh private field inside a live command turn. No draft, label
//! or reference list is a source of answer bytes.
use super::*;
use crate::terminal::input::Buffer;
use quip_types::secret_use::{NativeAsk, NativeUse};

impl<'a> Screen<'a> {
    pub(in crate::terminal::input::edit::slots::access) async fn answer(
        self,
        owner: &CancellationToken,
        ask: NativeAsk,
        expires: Instant,
        editor: &Editor,
        field: &Field,
        mut draw: impl FnMut(&[String]) -> Result<(), Rejected>,
    ) -> Result<(PromptGuard<'a>, Option<Buffer>), Rejected> {
        let mut guard = PromptGuard {
            screen: self,
            owner: owner.clone(),
            accepted: false,
        };
        if !ask.valid()
            || !editor.is_empty()
            || editor.queued.is_some()
            || editor.selection().is_some()
            || field.live()
            || !guard.screen.input.displayed_field(field, editor)
        {
            return Err(Rejected);
        }
        let mut show = |title: &str, instruction: &str| {
            let left = expires.saturating_duration_since(now());
            if left.is_zero() {
                return Err(Rejected);
            }
            let actor = ask.actor;
            draw(&[
                title.into(),
                format!("Root chat {}", actor.session),
                format!("Branch {}", actor.branch),
                format!("Run {}", actor.lease.run_id),
                format!("Epoch {}", actor.lease.epoch),
                format!("Invocation {}", ask.invocation),
                "The model receives an ID. Commands can read the secret.".into(),
                "Programs may save it or send it elsewhere.".into(),
                "Later approved turns can use it until you disconnect.".into(),
                format!(
                    "Request expires within {} s.",
                    left.as_secs() + u64::from(left.subsec_nanos() != 0)
                ),
                instruction.into(),
            ])
        };
        guard.drained().await?;
        show(
            "New secret requested",
            "Press e to open a private field. Press d to decline.",
        )?;
        guard.drained().await?;
        if !guard
            .read(async |input| input.ask_choice(b'e').await)
            .await?
        {
            return Ok((guard, None));
        }
        show(
            "Secret  /secret ******",
            "Type or paste one value. Enter seals it. Esc cancels.",
        )?;
        guard.drained().await?;
        let value = guard.read(async |input| input.answer(editor).await).await?;
        show(
            "Allow this secret for the current turn?",
            "Press a to allow. Press d to decline.",
        )?;
        guard.drained().await?;
        let allowed = guard
            .read(async |input| input.ask_choice(b'a').await)
            .await?;
        Ok((guard, allowed.then_some(value)))
    }
}

// Prefix every fragment and quote it independently so an untrusted
// command cannot add an instruction line, a control sequence or an
// ambiguous break. No truncation, hidden continuation or replacement.
fn public_rows(
    rows: &mut Vec<String>,
    view: &View,
    label: &str,
    text: &str,
) -> Result<(), Rejected> {
    if !text
        .bytes()
        .all(|b| b.is_ascii_graphic() || matches!(b, b' ' | b'\n' | b'\t'))
    {
        return Err(Rejected);
    }
    let room = view.width.checked_sub(label.len() + 6).ok_or(Rejected)?;
    let mut part = String::new();
    let mut used = 0;
    let mut marker = "=";
    for ch in text.chars() {
        let n = if matches!(ch, '\n' | '\t' | '"' | '\\') {
            2
        } else {
            1
        };
        if n > room || rows.len() >= view.height {
            return Err(Rejected);
        }
        if used + n > room {
            rows.push(format!(
                "{label} {marker} {}",
                serde_json::to_string(&part).map_err(|_| Rejected)?
            ));
            marker = "+";
            part.clear();
            used = 0;
        }
        used += n;
        part.push(ch);
    }
    rows.push(format!(
        "{label} {marker} {}",
        serde_json::to_string(&part).map_err(|_| Rejected)?
    ));
    Ok(())
}

fn command_rows(
    review: &NativeUse,
    expires: Instant,
    view: &View,
    confirming: bool,
) -> Result<Vec<String>, Rejected> {
    if !review.valid() || view.changed.is_cancelled() {
        return Err(Rejected);
    }
    let parent = review.parent();
    let child = review.child();
    let (title, instruction) = if confirming {
        (
            "Allow this private command once?",
            "Press a to allow once. Press d to decline. Esc cancels.",
        )
    } else {
        (
            "Review one private command",
            "Press e to review. Press d to decline. Esc cancels.",
        )
    };
    let direction = if review.selection.owner == parent {
        "Parent to child. The child runs the command."
    } else {
        "Child to parent. The parent runs the command."
    };
    let mut rows = vec![
        title.into(),
        direction.into(),
        format!("Parent chat {}", parent.session),
        format!("Parent branch {}", parent.branch),
        format!(
            "Parent run {}  epoch {}",
            parent.lease.run_id, parent.lease.epoch
        ),
        format!("Child chat {}", child.session),
        format!("Child branch {}", child.branch),
        format!(
            "Child run {}  epoch {}",
            child.lease.run_id, child.lease.epoch
        ),
        format!("Child assignment {}", child.assignment),
        format!("Invocation {}", review.invocation),
        "Borrowed IDs for this command only".into(),
    ];
    rows.extend(
        review
            .borrowed
            .iter()
            .map(|reference| reference.label().into()),
    );
    rows.push("JSON strings. Join + fragments without spaces or newlines.".into());
    public_rows(&mut rows, view, "Command", &review.operation.command)?;
    public_rows(&mut rows, view, "Stdin template", &review.operation.stdin)?;
    rows.push("The program can save the secret or send it elsewhere.".into());
    let left = expires.saturating_duration_since(now());
    rows.push(format!(
        "Review and execution must finish within {} s.",
        left.as_secs() + u64::from(left.subsec_nanos() != 0)
    ));
    rows.push(instruction.into());
    if left.is_zero()
        || rows.len() > view.height
        || rows.iter().any(|row| {
            row.len() >= view.width || !row.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
        })
    {
        return Err(Rejected);
    }
    Ok(rows)
}

impl<'a> Screen<'a> {
    pub(in crate::terminal::input::edit::slots::access) async fn review_use(
        self,
        owner: &CancellationToken,
        review: &NativeUse,
        expires: Instant,
        editor: &Editor,
        field: &Field,
        mut draw: impl FnMut(&[String]) -> Result<(), Rejected>,
    ) -> Result<(PromptGuard<'a>, bool), Rejected> {
        let mut guard = PromptGuard {
            screen: self,
            owner: owner.clone(),
            accepted: false,
        };
        if !editor.is_empty()
            || editor.queued.is_some()
            || editor.selection().is_some()
            || field.live()
            || !guard.screen.input.displayed_field(field, editor)
        {
            return Err(Rejected);
        }
        guard.drained().await?;
        for (confirming, key) in [(false, b'e'), (true, b'a')] {
            draw(&command_rows(
                review,
                expires,
                &guard.screen.view,
                confirming,
            )?)?;
            guard.drained().await?;
            let yes = guard
                .read(async |input| input.ask_choice(key).await)
                .await?;
            if now() >= expires {
                return Err(Rejected);
            }
            if !yes {
                return Ok((guard, false));
            }
        }
        Ok((guard, true))
    }
}

impl PromptGuard<'_> {
    // Pin the whole read. A foreground probe may interrupt a split key
    // or paste, but it cannot start a second attempt or skip a prefix.
    async fn read<T>(
        &mut self,
        read: impl AsyncFnOnce(&mut Input) -> Result<T, Rejected>,
    ) -> Result<T, Rejected> {
        self.current()?;
        let result = {
            let future = read(self.screen.input);
            tokio::pin!(future);
            loop {
                let deadline = self.screen.focus.deadline();
                tokio::select! {
                    biased;
                    () = self.owner.cancelled() => return Err(Rejected),
                    () = self.screen.view.changed.cancelled() => return Err(Rejected),
                    () = async {
                        match deadline {
                            Some(at) => tokio::time::sleep_until(at).await,
                            None => std::future::pending().await,
                        }
                    } => if !self.screen.focus.recheck().await { return Err(Rejected); },
                    result = &mut future => break result?,
                }
            }
        };
        self.drained().await?;
        Ok(result)
    }

    pub(in crate::terminal::input::edit::slots::access) fn finish_answer(
        mut self,
    ) -> Result<(), Rejected> {
        self.current()?;
        self.accepted = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        keymap::Keymap,
        terminal::input::{Feedback, pair},
    };
    use quip_types::{
        BranchId, CommandId, RunId, RunLease, SessionId, ToolInvocationId, secret_use::Actor,
    };
    use rustix::io::write;
    use std::time::Duration;
    use tokio::{sync::mpsc, time::timeout};

    const OPEN: &[u8] = b"\x1b[101;1:1u";
    const VALUE: &[u8] = b"synthetic-value\x1b[13;1:1u";
    const ALLOW: &[u8] = b"\x1b[97;1:1u";
    const DECLINE: &[u8] = b"\x1b[100u";

    fn pending() -> NativeAsk {
        let root = SessionId::new();
        NativeAsk {
            attachment: CommandId::new(),
            actor: Actor {
                session: root,
                root,
                parent: None,
                assignment: 0,
                branch: BranchId::new(),
                lease: RunLease {
                    run_id: RunId::new(),
                    epoch: 1,
                },
            },
            invocation: ToolInvocationId::new(),
            snapshot: CommandId::new(),
        }
    }

    async fn exercise(keys: &[&[u8]], draft: &str) -> Result<bool, Rejected> {
        let (writer, tty) = pair().unwrap();
        let mut input = Input::new(&tty).unwrap();
        let mut editor = Editor::new();
        editor.set_text(draft).unwrap();
        input
            .displayed(1, true, &editor, &Keymap::test_bindings(&[]))
            .unwrap();
        let mut focus = Focus::synthetic();
        let owner = CancellationToken::new();
        let view = View {
            width: 80,
            height: 24,
            changed: Default::default(),
        };
        let ask = pending();
        let field = Field::default();
        let (paint, mut frames) = mpsc::unbounded_channel();
        let screen = Screen::fixture(&mut input, &mut focus, view);
        let result = timeout(Duration::from_secs(3), async {
            let read = screen.answer(&owner, ask, now() + REVIEW_TIME, &editor, &field, |rows| {
                assert!(!rows.join("\n").contains("synthetic-value"));
                assert!(rows.contains(&format!("Invocation {}", ask.invocation)));
                paint.send(rows[0].clone()).map_err(|_| Rejected)
            });
            let driver = async {
                let cues = [
                    "New secret requested",
                    "Secret  /secret ******",
                    "Allow this secret for the current turn?",
                ];
                for (cue, bytes) in cues.iter().zip(keys) {
                    assert!(frames.recv().await.as_deref() == Some(*cue));
                    assert_eq!(write(&writer, bytes).unwrap(), bytes.len());
                }
            };
            let (result, ()) = tokio::join!(read, driver);
            let (guard, body) = result?;
            if let Some(value) = &body {
                assert!(value.as_bytes() == b"synthetic-value");
            }
            guard.finish_answer()?;
            Ok(body.is_some())
        })
        .await
        .unwrap();
        assert!(editor.text() == draft && !field.live());
        if result.is_err() {
            assert!(input.feedback() == Some(Feedback::Blocked) && !focus.verified());
        } else {
            assert!(input.idle().unwrap() && focus.verified());
        }
        result
    }

    #[tokio::test]
    async fn only_one_new_field_and_a_fresh_press_can_answer() {
        assert_eq!(exercise(&[OPEN, VALUE, ALLOW], "").await, Ok(true));
        assert_eq!(exercise(&[DECLINE], "").await, Ok(false));
        assert_eq!(exercise(&[OPEN, VALUE, DECLINE], "").await, Ok(false));
        assert!(exercise(&[], "existing draft").await.is_err());
    }

    #[tokio::test]
    async fn repeated_pasted_or_buffered_choices_never_answer() {
        for bytes in [
            ALLOW,
            b"e",
            b"\x1b[101;1:2u",
            b"\x1b[200~\x1b[101u\x1b[201~",
        ] {
            assert!(exercise(&[bytes], "").await.is_err());
        }
        for bytes in [b"\r".as_slice(), b"\x1b[O", b"value\r\x1b[97u"] {
            assert!(exercise(&[OPEN, bytes], "").await.is_err());
        }
        for bytes in [
            OPEN,
            b"a",
            b"\x1b[13u",
            b"\x1b[97;1:2u",
            b"\x1b[97u!",
            b"\x1b[200~\x1b[97u\x1b[201~",
        ] {
            assert!(exercise(&[OPEN, VALUE, bytes], "").await.is_err());
        }
    }
    fn command(downward: bool) -> NativeUse {
        use quip_types::secret_use::{Run, Selection};
        let ask = pending();
        let parent = ask.actor;
        let child = Actor {
            session: SessionId::new(),
            root: parent.root,
            parent: Some(parent.session),
            assignment: 41,
            branch: BranchId::new(),
            lease: RunLease {
                run_id: RunId::new(),
                epoch: 1,
            },
        };
        let (owner, recipient) = if downward {
            (parent, child)
        } else {
            (child, parent)
        };
        let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        NativeUse {
            attachment: ask.attachment,
            snapshot: ask.snapshot,
            invocation: ask.invocation,
            selection: Selection { owner, recipient },
            operation: Run {
                command: "synthetic-check".into(),
                stdin: format!("{}\n", reference.label()),
            },
            borrowed: vec![reference],
        }
    }

    #[test]
    fn native_command_shows_both_roles_and_the_exact_unexpanded_input() {
        let view = View {
            width: 80,
            height: 24,
            changed: Default::default(),
        };
        for downward in [true, false] {
            let review = command(downward);
            for confirm in [false, true] {
                let rows = command_rows(&review, now() + REVIEW_TIME, &view, confirm).unwrap();
                assert!(rows[1].starts_with(if downward {
                    "Parent to child."
                } else {
                    "Child to parent."
                }));
                assert!(
                    rows.iter()
                        .any(|row| row.starts_with("Review and execution must finish within "))
                );
                assert!(rows.contains(&format!("Parent chat {}", review.parent().session)));
                assert!(rows.contains(&format!("Child chat {}", review.child().session)));
                assert!(rows.contains(&format!("Child assignment {}", review.child().assignment)));
                assert!(rows.contains(&review.borrowed[0].label().to_owned()));
                assert!(rows.contains(&r#"Command = "synthetic-check""#.to_owned()));
                assert!(rows.contains(&format!(
                    "Stdin template = {}",
                    serde_json::to_string(&review.operation.stdin).unwrap()
                )));
                assert!(
                    rows.iter()
                        .any(|row| row.contains("save the secret or send it"))
                );
            }
        }
    }

    #[test]
    fn native_command_fails_closed_on_unsafe_clipped_or_expired_reviews() {
        let mut view = View {
            width: 80,
            height: 24,
            changed: Default::default(),
        };
        let end = now() + REVIEW_TIME;
        let mut review = command(true);
        assert!(command_rows(&review, now(), &view, false).is_err());
        for invalid in ["\x1b[0m", "\u{202e}", "\r", "\x7f"] {
            let mut unsafe_command = review.clone();
            unsafe_command.operation.command.push_str(invalid);
            assert!(command_rows(&unsafe_command, end, &view, true).is_err());
            let mut unsafe_input = review.clone();
            unsafe_input.operation.stdin.push_str(invalid);
            assert!(command_rows(&unsafe_input, end, &view, true).is_err());
        }
        view.height = 17;
        assert!(command_rows(&review, end, &view, false).is_err());
        view.height = 24;
        review.operation.command = "x".repeat(2048);
        assert!(command_rows(&review, end, &view, true).is_err());
        review.operation.command = "x\n\"\\\t".repeat(20);
        let text: String = command_rows(&review, end, &view, true)
            .unwrap()
            .iter()
            .filter(|row| row.starts_with("Command "))
            .map(|row| serde_json::from_str::<String>(&row[10..]).unwrap())
            .collect();
        assert_eq!(text, review.operation.command);
        view.width = 40;
        assert!(command_rows(&review, end, &view, false).is_err());
    }

    async fn exercise_command(keys: &[&[u8]]) -> Result<bool, Rejected> {
        let (writer, tty) = pair().unwrap();
        let mut input = Input::new(&tty).unwrap();
        let editor = Editor::new();
        input
            .displayed(1, true, &editor, &Keymap::test_bindings(&[]))
            .unwrap();
        let review = command(true);
        let mut focus = Focus::synthetic();
        let view = View {
            width: 80,
            height: 24,
            changed: Default::default(),
        };
        let screen = Screen::fixture(&mut input, &mut focus, view);
        let field = Field::default();
        let owner = CancellationToken::new();
        let (paint, mut frames) = mpsc::unbounded_channel();
        timeout(Duration::from_secs(3), async {
            let read = screen.review_use(
                &owner,
                &review,
                now() + REVIEW_TIME,
                &editor,
                &field,
                |rows| paint.send(rows[0].clone()).map_err(|_| Rejected),
            );
            let driver = async {
                for (cue, bytes) in [
                    "Review one private command",
                    "Allow this private command once?",
                ]
                .iter()
                .zip(keys)
                {
                    assert_eq!(frames.recv().await.as_deref(), Some(*cue));
                    assert_eq!(write(&writer, bytes).unwrap(), bytes.len());
                }
            };
            let (result, ()) = tokio::join!(read, driver);
            let (guard, approved) = result?;
            guard.finish_answer()?;
            Ok(approved)
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn native_command_only_accepts_two_separate_fresh_choices() {
        assert_eq!(exercise_command(&[OPEN, ALLOW]).await, Ok(true));
        assert_eq!(exercise_command(&[DECLINE]).await, Ok(false));
        assert_eq!(exercise_command(&[OPEN, DECLINE]).await, Ok(false));
        for bytes in [
            ALLOW,
            b"e",
            b"\x1b[101u\x1b[97u",
            b"\x1b[200~\x1b[101u\x1b[201~",
            b"\x1b[27u",
        ] {
            assert!(exercise_command(&[bytes]).await.is_err());
        }
        for bytes in [
            OPEN,
            b"a",
            b"\x1b[97;1:2u",
            b"\x1b[O",
            b"\x1b[97u!",
            b"\x1b[27u",
        ] {
            assert!(exercise_command(&[OPEN, bytes]).await.is_err());
        }
    }
}
