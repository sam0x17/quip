//! A separate candidate never selects itself. All changes share the
//! inventory lock with probe receipts, history and model removal.
use super::*;
use crate::capacity::ReceiptGuard;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Active {
    schema: u32,
    model: String,
    revision: String,
    approved: Option<Record>,
}

impl Reviewed {
    /// Compare one atomic snapshot with the exact record already validated
    /// for this launch. Revoking and approving the same evidence again must
    /// leave the old worker retired.
    pub(crate) fn approval(&self, state: &Path) -> impl Fn() -> bool + Send + Sync + 'static {
        let directory = state.join("capacity");
        let revision = self.revision.clone();
        let digest = self.digest.clone();
        move || {
            matches!(Active::read(&directory), Ok(Some(active))
                if active.revision == revision
                    && active.approved.as_ref().is_some_and(|record| record.digest() == digest))
        }
    }
}

impl Active {
    fn valid(&self) -> Result<(), &'static str> {
        if self.schema != 1
            || self.model != MODEL
            || self.approved.as_ref().is_some_and(|r| !r.ours())
            || self.revision.parse::<quip_types::CommandId>().is_err()
        {
            return Err(INVALID);
        }
        Ok(())
    }

    fn read(dir: &Path) -> io::Result<Option<Self>> {
        read_record(dir, &names()[0], MAX_BYTES, Self::valid)
    }

    pub(super) fn reviewed(
        state: &Path,
        launch: &Launch,
        expected: &str,
    ) -> Option<(String, Record)> {
        let active = Self::read(&state.join("capacity")).ok()??;
        let record = active.approved?;
        record.validate(launch, expected).ok()?;
        Some((active.revision, record))
    }

    fn changed(record: Option<Record>) -> Self {
        Self {
            schema: 1,
            model: MODEL.into(),
            revision: quip_types::CommandId::new().to_string(),
            approved: record,
        }
    }

    fn replace(&self, guard: &ReceiptGuard, prior: Option<&str>) -> io::Result<()> {
        let dir = guard.directory.path();
        let active = Self::read(dir)?;
        if active.as_ref().map(|a| a.revision.as_str()) != prior {
            return Err(io::Error::other(STALE));
        }
        let bytes = record_bytes(self, MAX_BYTES, Self::valid)?;
        guard.replace_verified(&names()[0], &bytes)
    }

    // The caller has independently replayed this exact archive, and
    // supplies the revision it read before starting that replay.
    pub(super) fn promote(
        state: &Path,
        launch: &Launch,
        expected: &str,
        prior: Option<&str>,
    ) -> io::Result<String> {
        let guard = ReceiptGuard::acquire(state)?;
        let record = read_record::<Record>(guard.directory.path(), &names()[1], MAX_BYTES, |r| {
            r.validate(launch, expected)
        })?
        .ok_or_else(|| io::Error::other(STALE))?;
        let active = Self::changed(Some(record));
        active.replace(&guard, prior)?;
        Ok(active.revision)
    }

    pub(super) fn disable(state: &Path, prior: &str) -> io::Result<String> {
        let guard = ReceiptGuard::acquire(state)?;
        let next = Self::changed(None);
        next.replace(&guard, Some(prior))?;
        Ok(next.revision)
    }

    pub(super) fn stage(
        state: &Path,
        launch: &Launch,
        expected: &str,
        record: &Record,
    ) -> io::Result<()> {
        record
            .validate(launch, expected)
            .map_err(io::Error::other)?;
        let guard = ReceiptGuard::acquire(state)?;
        let dir = guard.directory.path();
        Self::read(dir)?;
        let name = &names()[1];
        if let Some(old) = read_record::<Record>(dir, name, MAX_BYTES, |r| {
            r.ours().then_some(()).ok_or(INVALID)
        })? && &old == record
        {
            return Ok(());
        }
        let bytes = record_bytes(record, MAX_BYTES, |r| r.validate(launch, expected))?;
        guard.replace_verified(name, &bytes)
    }

    pub(super) fn owned(bytes: &[u8]) -> bool {
        crate::capacity::records::decode_record::<Self>(bytes, Self::valid).is_ok()
    }
}

#[test]
fn a_late_promotion_cannot_restore_revoked_capacity_or_replace_a_different_candidate() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let (launch, record) = super::tests::checked();
    let first = record.digest();
    record.stage(state, &launch, &first).unwrap();
    assert!(launch.saved(state, &first).is_none());
    let active = Active::promote(state, &launch, &first, None).unwrap();
    let mut replacement = record.clone();
    replacement.measured_at_ms += 1;
    let second = replacement.digest();
    replacement.stage(state, &launch, &second).unwrap();
    assert!(Active::promote(state, &launch, &first, Some(&active)).is_err());
    assert_eq!(launch.saved(state, &first), Some(record.clone()));
    let guard = ReceiptGuard::acquire(state).unwrap();
    assert!(Active::disable(state, &active).is_err());
    assert!(Active::promote(state, &launch, &second, Some(&active)).is_err());
    assert!(record.stage(state, &launch, &first).is_err());
    drop(guard);
    let revoked = Active::disable(state, &active).unwrap();
    assert_ne!(revoked, active);
    assert!(launch.saved(state, &first).is_none());
    assert!(Active::promote(state, &launch, &second, Some(&active)).is_err());
    assert!(Active::promote(state, &launch, &second, None).is_err());
    assert!(launch.saved(state, &second).is_none());
    let current = Active::promote(state, &launch, &second, Some(&revoked)).unwrap();
    assert_ne!(current, active);
    assert!(Active::disable(state, &active).is_err());
    assert_eq!(launch.saved(state, &second), Some(replacement));
    record.stage(state, &launch, &first).unwrap();
    assert!(Active::promote(state, &launch, &second, Some(&current)).is_err());
}

#[test]
fn approval_reloads_an_ambiguous_rename_and_retries_the_barrier() {
    use quip_types::fault::{Action, Errno, FaultPlan};
    let root = tempfile::tempdir().unwrap();
    let state = root.path();
    let directory = state.join("capacity");
    let (launch, record) = super::tests::checked();
    let expected = record.digest();
    let fail = |step: &str, file: usize| {
        FaultPlan::new()
            .at(
                &format!("settings.write.{step}/{}", names()[file]),
                Action::Error(Errno::Eio),
            )
            .scoped(&directory)
            .install()
    };
    {
        let fault = fail("after_rename", 1);
        record.stage(state, &launch, &expected).unwrap();
        assert_eq!(fault.hits("settings.write.after_rename"), 1);
        assert!(launch.saved(state, &expected).is_none());
    }
    {
        let _fault = fail("before_rename", 0);
        assert!(Active::promote(state, &launch, &expected, None).is_err());
        assert!(Active::read(&directory).unwrap().is_none());
    }
    let current = {
        let fault = fail("after_rename", 0);
        let current = Active::promote(state, &launch, &expected, None).unwrap();
        assert_eq!(fault.hits("settings.write.after_rename"), 1);
        assert_eq!(Active::read(&directory).unwrap().unwrap().revision, current);
        current
    };
    {
        let _fault = fail("before_rename", 0);
        assert!(Active::disable(state, &current).is_err());
        assert_eq!(launch.saved(state, &expected).unwrap(), record);
    }
    let revoked = {
        let fault = fail("after_rename", 0);
        let revision = Active::disable(state, &current).unwrap();
        assert_eq!(fault.hits("settings.write.after_rename"), 1);
        revision
    };
    assert_ne!(revoked, current);
    assert_eq!(Active::read(&directory).unwrap().unwrap().revision, revoked);
    assert!(launch.saved(state, &expected).is_none());
    assert!(Active::promote(state, &launch, &expected, Some(&current)).is_err());
}
