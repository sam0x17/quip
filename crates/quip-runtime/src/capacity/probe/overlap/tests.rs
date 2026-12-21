use super::*;
use crate::capacity::digest;

const WORKER: (u32, u64) = (23, 900);

fn replies(trial: &Trial<'_>, depths: Vec<u64>) -> Vec<Reply> {
    depths
        .into_iter()
        .enumerate()
        .rev()
        .map(|(slot, input)| Reply {
            id: trial.id.clone(),
            slot: slot as u32,
            input,
        })
        .collect()
}

fn sample(trial: &mut Trial<'_>, count: u64) {
    let rows: Vec<_> = (0..trial.target.shape.sequences())
        .map(|id| {
            serde_json::json!({
                "id": id, "n_ctx":trial.target.backend_window, "is_processing":true, "id_task":id+1,
                "next_token":[{"n_decoded": count}]
            })
        })
        .collect();
    assert!(
        trial
            .observe(WORKER, &serde_json::to_vec(&rows).unwrap())
            .unwrap()
    );
}

pub(in crate::capacity) fn scripted(target: Target<'_>) -> Option<Proof> {
    let (mut trial, depths) = Trial::start(target, WORKER).ok()?;
    let answers = replies(&trial, depths);
    sample(&mut trial, 1);
    sample(&mut trial, 1 + MIN_JOINT);
    trial.finish(answers).unwrap()
}

fn pair() -> (Trial<'static>, Vec<u64>) {
    const KEY: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    Trial::start(
        Target {
            shape: LinuxLayout::shared(2, KvCache::Q8, 262_144).unwrap(),
            backend_window: 262_144,
            allocation_digest: KEY,
            primary_digest: KEY,
            run_id: "try-2",
        },
        WORKER,
    )
    .unwrap()
}

#[test]
fn reserve_outputs_and_use_the_actual_shared_pool() {
    let (_, depths) = pair();
    let usable = 262_144 - 1024 - 2 * 256;
    assert_eq!(
        depths,
        [usable * 55 / 100 - OUTPUT, usable * 40 / 100 - OUTPUT]
    );
    assert_eq!(
        targets(Layout::Fixed, KvCache::F16, 2, 131_072).unwrap(),
        [131_072 - OUTPUT; 2]
    );
    assert_eq!(
        targets(Layout::Shared, KvCache::Q8, 4, 262_144).unwrap(),
        [(262_144 - 2048) / 4 - OUTPUT; 4]
    );
    assert!(targets(Layout::Shared, KvCache::F16, 1, 262_144).is_none());
    assert!(targets(Layout::Shared, KvCache::F16, 2, 65_536).is_none());
    let (p, _) = pair();
    let mut target = p.target;
    target.backend_window /= 2;
    assert!(Trial::start(target, WORKER).is_err());
    let mut target = pair().0.target;
    target.shape.layout = Layout::Fixed;
    assert!(Trial::start(target, WORKER).is_err());
}

#[test]
fn replies_cannot_fill_another_burst_or_slot() {
    for issue in 0..6 {
        let (mut trial, depths) = pair();
        let mut answers = replies(&trial, depths);
        sample(&mut trial, 2);
        sample(&mut trial, 300);
        match issue {
            0 => answers.clear(),
            1 => answers[0].slot = answers[1].slot,
            2 => answers[0].input -= SIZING_WINDOW_TOKENS + 1,
            3 => answers[0].input += 1,
            4 => answers[0].id = pair().0.id,
            _ => assert!(trial.observe((23, 901), b"[]").is_err()),
        }
        assert!(trial.finish(answers).is_err());
    }
}

#[test]
fn distinguish_void_overlap_from_an_unrelated_or_invalid_measurement() {
    let (mut trial, depths) = pair();
    let answers = replies(&trial, depths);
    sample(&mut trial, 1);
    sample(&mut trial, MIN_JOINT);
    assert!(trial.finish(answers).unwrap().is_none());
    let (mut trial, depths) = pair();
    let mut answers = replies(&trial, depths);
    answers[1].input -= SIZING_WINDOW_TOKENS;
    sample(&mut trial, 1);
    sample(&mut trial, 1 + MIN_JOINT);
    let proof = trial.finish(answers).unwrap().unwrap();
    assert!(proof.evidence.valid(2, 262_144));
    assert!(!proof.evidence.valid(3, 262_144));
    let json = serde_json::to_string(&proof.evidence).unwrap();
    assert!(!json.contains("id_task"));
    assert!(!json.contains("try-2"));
    assert!(
        proof
            .checked("try-2", &digest(&["other"]), &digest(&["wrong"]))
            .is_none()
    );
}
