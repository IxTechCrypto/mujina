use super::{AutoTuneRequest, AutoTuneStatus, TuneChoice, TuneTarget};

pub(crate) fn live_choice(status: &AutoTuneStatus) -> Option<TuneChoice> {
    if !status.enabled {
        return None;
    }
    status
        .target
        .map(TuneChoice::Target)
        .or_else(|| status.profile.map(TuneChoice::Profile))
}

// Mirror dashboard applyOwner: submitting the same target must not restart tuning.
pub(crate) fn tuner_request(
    key: &str,
    val: &str,
    status: &AutoTuneStatus,
) -> Result<AutoTuneRequest, &'static str> {
    let mut req = AutoTuneRequest::default();
    match (key, val) {
        ("power", "0")
            if matches!(
                live_choice(status),
                Some(TuneChoice::Target(TuneTarget::Power(_)))
            ) =>
        {
            req.profile = Some(None)
        }
        ("power", _) => {
            let w = val.parse::<u8>().map_err(|_| "Invalid watts")?;
            if !matches!(w, 20 | 40 | 60 | 80 | 100 | 120 | 137) {
                return Err("Invalid watts");
            }
            req.target = Some(TuneTarget::Power(f32::from(w)));
            req.continuous = Some(status.continuous);
        }
        ("tuner", "continuous_on" | "continuous_off") => {
            if !status.enabled {
                return Err("Pick a profile");
            }
            req.continuous = Some(val == "continuous_on");
            if req.continuous == Some(status.continuous) {
                return Err("No change");
            }
        }
        ("tuner", _) => {
            let profile = super::parse_directive(val).map_err(|_| "Invalid profile")?;
            req.profile = Some(profile);
            req.continuous = profile.map(|_| status.continuous);
        }
        _ => return Err("Invalid request"),
    }
    req.validate().map_err(|_| "Invalid target")?;
    if req.profile_change() == Some(live_choice(status)) {
        return Err("No change");
    }
    Ok(req)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn panel_matches_dashboard_requests() {
        let status = AutoTuneStatus {
            enabled: true,
            continuous: true,
            target: Some(TuneTarget::Power(80.)),
            ..Default::default()
        };
        for (key, val, json) in [
            (
                "power",
                "120",
                r#"{"board_name":"nano3s-0","target":{"axis":"power","value":120},"continuous":true}"#,
            ),
            (
                "tuner",
                "balanced",
                r#"{"enabled":true,"profile":"balanced","continuous":true}"#,
            ),
            ("tuner", "off", r#"{"enabled":false,"profile":null}"#),
            ("power", "0", r#"{"enabled":false,"profile":null}"#),
            (
                "tuner",
                "continuous_off",
                r#"{"enabled":true,"continuous":false}"#,
            ),
        ] {
            let panel = tuner_request(key, val, &status).unwrap();
            let web: AutoTuneRequest = serde_json::from_str(json).unwrap();
            web.validate().unwrap();
            assert_eq!(panel.profile_change(), web.profile_change());
            assert_eq!(panel.continuous, web.continuous);
            assert_eq!(panel.per_chip, web.per_chip);
            assert_eq!(panel.chip_temp_target_c, web.chip_temp_target_c);
        }
    }
    #[test]
    fn unchanged_targets_and_invalid_commands_do_not_restart() {
        let status = AutoTuneStatus {
            enabled: true,
            target: Some(TuneTarget::Power(80.)),
            ..Default::default()
        };
        for (key, val) in [
            ("power", "80"),
            ("power", "140"),
            ("tuner", "bogus"),
            ("tuner", "continuous_off"),
        ] {
            assert!(tuner_request(key, val, &status).is_err());
        }
        let off = AutoTuneStatus::default();
        assert!(tuner_request("tuner", "continuous_on", &off).is_err());
        for v in ["quiet", "efficient", "balanced", "max_hash"] {
            assert!(tuner_request("tuner", v, &off).is_ok())
        }
    }
}
