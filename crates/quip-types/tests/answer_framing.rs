//! The framing of a one-turn answer run reads back as the cause it was
//! written from.

use quip_types::AnswerCause;

#[test]
fn every_answer_cause_reads_back_from_its_framing() {
    for (cause, back) in [
        (AnswerCause::Finished { failed: false }, "complete"),
        (AnswerCause::Finished { failed: true }, "failed"),
        (
            AnswerCause::Paused {
                why: "paused by your parent".into(),
            },
            "paused",
        ),
        (
            AnswerCause::Paused {
                why: "paused because Mr. Smith's chat is paused".into(),
            },
            "paused",
        ),
        (AnswerCause::GoalBlocked, "blocked"),
    ] {
        let framing = cause.framing("agent_send (update, question, answer)");
        assert!(framing.starts_with(&cause.sentence()), "{framing}");
        assert_eq!(
            AnswerCause::parse(&framing),
            Some(cause.clone()),
            "{framing}"
        );
        assert_eq!(cause.returns_to(), back);
    }
    assert_eq!(AnswerCause::parse("You are paused."), None);
    assert_eq!(AnswerCause::parse("Read the mail below."), None);
}
