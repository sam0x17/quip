//! Keep legacy capacity pins in their original settings. A rows plan must
//! be explicit and cannot compete with another source of truth.

use super::{CapacityPins, CapacityPlanSettings, CopySettings, Memory, rows_check::Rows};
use crate::settings::{ExecutionSettings, Settings, SettingsError, SettingsResult};
use std::num::NonZeroU32;

impl CapacityPlanSettings {
    pub fn rows(sequences: u8, window_tokens: u64) -> Self {
        Self {
            copies: vec![CopySettings {
                sequences: Some(sequences),
                ..Default::default()
            }],
            window_tokens: Some(window_tokens),
            ..Default::default()
        }
    }

    pub(crate) fn validate_rows(
        &self,
        execution: &ExecutionSettings,
    ) -> Result<Rows, &'static str> {
        let ExecutionSettings::ManagedOmlx(mac) = execution else {
            return Err("capacity.plan requires managed oMLX");
        };
        if mac.instances.is_some() || mac.ple_ssd_offload() || mac.context_tokens.is_some() {
            return Err(
                "remove execution.instances, execution.context_tokens and execution.qwen4_ple_ssd_offload before setting capacity.plan",
            );
        }
        let [copy] = self.copies.as_slice() else {
            return Err("capacity.plan requires one resident copy");
        };
        let rows = Rows::new(
            copy.sequences.unwrap_or_default(),
            self.window_tokens.unwrap_or_default(),
        )?;
        let mut expected = Self::rows(rows.count, rows.window);
        if copy.memory == Some(Memory::Resident) {
            expected.copies[0].memory = copy.memory;
        }
        if *self != expected {
            return Err("capacity.plan supports only resident Mac rows with one window");
        }
        Ok(rows)
    }
}

impl Settings {
    /// Translate the legacy pins for evaluation without rewriting the file.
    pub fn capacity_plan(&self) -> CapacityPins {
        if let Some(plan) = &self.capacity.plan {
            return plan.clone().into();
        }
        let copies = match &self.execution {
            ExecutionSettings::ManagedOmlx(mac) => {
                let Some(count) = mac.instances else {
                    return if mac.ple_ssd_offload() {
                        CapacityPins::AutomaticSsd
                    } else {
                        CapacityPins::default()
                    };
                };
                vec![
                    CopySettings {
                        memory: mac.ple_ssd_offload().then_some(Memory::SsdPle),
                        ..Default::default()
                    };
                    count.get().min(16) as usize
                ]
            }
            ExecutionSettings::ManagedLlamaCpp(linux) if linux.context_tokens.is_some() => {
                vec![CopySettings {
                    pool_tokens: linux.context_tokens.map(u64::from),
                    ..Default::default()
                }]
            }
            _ => Vec::new(),
        };
        CapacityPlanSettings {
            copies,
            ..Default::default()
        }
        .into()
    }

    /// Save expressible choices with the original keys. Validate a copy
    /// first so a refused plan cannot clear an existing pin.
    pub fn set_capacity_plan(&mut self, plan: impl Into<CapacityPins>) -> SettingsResult<()> {
        let mut next = self.clone();
        next.capacity.plan = None;
        let CapacityPins::Plan(plan) = plan.into() else {
            let ExecutionSettings::ManagedOmlx(mac) = &mut next.execution else {
                return Err(SettingsError::Invalid("SSD backing requires managed oMLX"));
            };
            if !mac.supports_ple_offload() {
                return Err(SettingsError::Invalid("SSD backing requires Qwen4"));
            }
            mac.instances = None;
            mac.qwen4_ple_ssd_offload = true;
            next.validate()?;
            *self = next;
            return Ok(());
        };
        let legacy = plan.window_tokens.is_none() && plan.sub_agents.is_none();
        match &mut next.execution {
            ExecutionSettings::ManagedOmlx(mac) => {
                mac.instances = None;
                if mac.supports_ple_offload() {
                    mac.qwen4_ple_ssd_offload = false;
                }
                let memory = plan.copies.first().and_then(|copy| copy.memory);
                let uniform = plan.copies.iter().all(|copy| {
                    *copy
                        == CopySettings {
                            memory,
                            ..Default::default()
                        }
                });
                if legacy && uniform && memory != Some(Memory::Resident) && plan.copies.len() <= 16
                {
                    mac.instances = NonZeroU32::new(plan.copies.len() as u32);
                    if memory == Some(Memory::SsdPle) {
                        if !mac.supports_ple_offload() {
                            return Err(SettingsError::Invalid("SSD backing requires Qwen4"));
                        }
                        mac.qwen4_ple_ssd_offload = true;
                    }
                } else {
                    next.capacity.plan = Some(plan);
                }
            }
            ExecutionSettings::ManagedLlamaCpp(linux) if legacy => {
                linux.context_tokens = match plan.copies.as_slice() {
                    [] => None,
                    [copy]
                        if *copy
                            == CopySettings {
                                pool_tokens: copy.pool_tokens,
                                ..Default::default()
                            } =>
                    {
                        copy.pool_tokens
                            .map(u32::try_from)
                            .transpose()
                            .map_err(|_| SettingsError::Invalid("invalid Linux context pin"))?
                    }
                    _ => return Err(SettingsError::Invalid("unsupported Linux capacity plan")),
                };
            }
            _ => {
                return Err(SettingsError::Invalid(
                    "this capacity plan requires a managed engine",
                ));
            }
        }
        next.validate()?;
        *self = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{ManagedLlamaSettings, ManagedOmlxSettings};

    fn mac() -> Settings {
        Settings {
            execution: ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new(
                "/bin/python".into(),
            )),
            ..Settings::default()
        }
    }

    #[test]
    fn legacy_pins_round_trip_with_the_original_keys() {
        let mut settings = mac();
        assert_eq!(settings.capacity_plan(), CapacityPins::default());
        let ExecutionSettings::ManagedOmlx(managed) = &mut settings.execution else {
            unreachable!()
        };
        managed.instances = NonZeroU32::new(2);
        managed.qwen4_ple_ssd_offload = true;
        let mut restored = mac();
        let CapacityPins::Plan(plan) = settings.capacity_plan() else {
            panic!("expected an explicit plan");
        };
        assert_eq!(plan.copies.len(), 2);
        assert!(plan.copies.iter().all(|c| c.memory == Some(Memory::SsdPle)));
        restored.set_capacity_plan(plan).unwrap();
        assert_eq!(settings.to_toml().unwrap(), restored.to_toml().unwrap());

        settings.execution = ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings {
            context_tokens: Some(184_320),
            ..Default::default()
        });
        restored.execution = ExecutionSettings::ManagedLlamaCpp(Default::default());
        let CapacityPins::Plan(plan) = settings.capacity_plan() else {
            panic!("expected an explicit plan");
        };
        assert_eq!(plan.copies[0].pool_tokens, Some(184_320));
        restored.set_capacity_plan(plan).unwrap();
        assert_eq!(settings.to_toml().unwrap(), restored.to_toml().unwrap());
    }

    #[test]
    fn ssd_only_preserves_automatic_copies_and_rejects_other_engines() {
        let mut settings = mac();
        let ExecutionSettings::ManagedOmlx(managed) = &mut settings.execution else {
            unreachable!()
        };
        managed.qwen4_ple_ssd_offload = true;
        let encoded = settings.to_toml().unwrap();
        let pins = Settings::from_toml(&encoded).unwrap().capacity_plan();
        assert_eq!(pins, CapacityPins::AutomaticSsd);
        let mut restored = mac();
        restored
            .set_capacity_plan(CapacityPlanSettings::rows(4, 131_072))
            .unwrap();
        restored.set_capacity_plan(pins.clone()).unwrap();
        assert_eq!(restored.to_toml().unwrap(), encoded);
        restored.execution = ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings {
            context_tokens: Some(184_320),
            ..Default::default()
        });
        let before = restored.to_toml().unwrap();
        assert!(restored.set_capacity_plan(pins).is_err());
        assert_eq!(restored.to_toml().unwrap(), before);
    }

    #[test]
    fn resident_plans_ignore_and_keep_the_preference_for_qwen_peers() {
        for entry in quip_models::catalog::MODEL_CATALOG {
            if entry.family == quip_models::catalog::QWEN4_FAMILY {
                continue;
            }
            let mut settings = mac();
            let ExecutionSettings::ManagedOmlx(managed) = &mut settings.execution else {
                unreachable!()
            };
            managed.model = entry.id.into();
            managed.qwen4_ple_ssd_offload = true;
            assert_eq!(settings.capacity_plan(), CapacityPins::default());
            assert!(
                settings
                    .set_capacity_plan(CapacityPins::AutomaticSsd)
                    .is_err()
            );
            settings
                .set_capacity_plan(CapacityPlanSettings::rows(2, 65_536))
                .unwrap();
            settings.set_capacity_plan(CapacityPins::default()).unwrap();
            let ExecutionSettings::ManagedOmlx(managed) = &settings.execution else {
                unreachable!()
            };
            assert!(managed.qwen4_ple_ssd_offload);
            assert!(!managed.ple_ssd_offload());
        }
    }

    #[test]
    fn rows_require_one_explicit_copy_and_a_valid_window() {
        let mut settings = mac();
        let plan = CapacityPlanSettings::rows(4, 131_072);
        settings.set_capacity_plan(plan.clone()).unwrap();
        let encoded = settings.to_toml().unwrap();
        assert!(encoded.contains("[[capacity.plan.copies]]"));
        assert_eq!(
            Settings::from_toml(&encoded).unwrap().capacity.plan,
            Some(plan)
        );
        for (n, w) in [
            (0, 65536),
            (1, 65536),
            (17, 65536),
            (4, 8192),
            (4, 196608),
            (4, 1_048_576),
        ] {
            assert!(
                settings
                    .set_capacity_plan(CapacityPlanSettings::rows(n, w))
                    .is_err()
            );
            assert_eq!(settings.to_toml().unwrap(), encoded);
        }
        let ExecutionSettings::ManagedOmlx(managed) = &mut settings.execution else {
            unreachable!()
        };
        managed.instances = NonZeroU32::new(1);
        assert!(settings.validate().is_err());
        settings.execution = ExecutionSettings::ManagedLlamaCpp(Default::default());
        assert!(settings.validate().is_err());
    }
}
