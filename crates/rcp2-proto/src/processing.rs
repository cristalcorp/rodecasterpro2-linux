//! Channel processing settings the host may write, and their units.
//!
//! The list is closed on purpose (hardware safety, D-017): the properties the
//! official app writes when it loads a preset, the processing switches, and
//! the remaining settings shown on the screen. Faders, mutes, input gain,
//! effects, `SYSTEM` and anything else are left out.
//!
//! Units: the formulas measured on firmware 1.7.6 by comparing state dumps
//! (read only); one knob step is 0.01 of raw value. A setting whose formula
//! is not established is written raw only.

use crate::tree::{Node, Var};
use crate::write::{Message, WriteValue};

/// How a raw value (0 to 1) maps to what the board's screen shows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Scale {
    /// `from + span·v` (dB, %). The screen shows the nearest step.
    Linear {
        /// Value at 0.
        from: f64,
        /// Value at 1 minus value at 0.
        span: f64,
        /// Unit shown.
        unit: &'static str,
    },
    /// `from + span·v²` (Hz, ratio).
    Square {
        /// Value at 0.
        from: f64,
        /// Value at 1 minus value at 0.
        span: f64,
        /// Unit shown.
        unit: &'static str,
    },
    /// `base × ratio^v` (ms, Hz).
    Log {
        /// Value at 0.
        base: f64,
        /// Value at 1 divided by value at 0.
        ratio: f64,
        /// Unit shown.
        unit: &'static str,
    },
    /// Noise Gate Range: `-100 × (1 - √(1 - v))` dB, 0 at v = 0.
    GateRange,
    /// HPF slope: `6 + 18·v` dB/Oct, in four steps (v = 0, ⅓, ⅔, 1).
    Slope,
    /// Shown as the raw value (Noise Gate Hysteresis).
    Plain,
    /// No established formula: written raw only.
    Unknown,
}

/// What a setting holds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    /// A switch (boolean property).
    Switch,
    /// A level from 0 to 1, shown in a unit.
    Level(Scale),
}

/// One setting the host may write on a channel strip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Setting {
    /// Property name on the `CHANNEL` node.
    pub property: &'static str,
    /// What it holds.
    pub kind: Kind,
}

const fn switch(property: &'static str) -> Setting {
    Setting {
        property,
        kind: Kind::Switch,
    }
}

const fn level(property: &'static str, scale: Scale) -> Setting {
    Setting {
        property,
        kind: Kind::Level(scale),
    }
}

const DB_THRESHOLD: Scale = Scale::Linear {
    from: -60.0,
    span: 60.0,
    unit: "dB",
};
const DB_EQ_GAIN: Scale = Scale::Linear {
    from: -12.0,
    span: 24.0,
    unit: "dB",
};
const DB_MAKEUP: Scale = Scale::Linear {
    from: 0.0,
    span: 9.0,
    unit: "dB",
};
const PERCENT: Scale = Scale::Linear {
    from: 0.0,
    span: 100.0,
    unit: "%",
};
const LOW_HZ: Scale = Scale::Square {
    from: 20.0,
    span: 180.0,
    unit: "Hz",
};
const FAST_MS: Scale = Scale::Log {
    base: 0.1,
    ratio: 100.0,
    unit: "ms",
};
const SLOW_MS: Scale = Scale::Log {
    base: 50.0,
    ratio: 40.0,
    unit: "ms",
};

/// Every setting the host may write (W3 of `05-Etats-et-flux` § 7 bis).
pub const SETTINGS: &[Setting] = &[
    // Switches: `true` is the property's own meaning (`hpfOn` true = filter
    // on, established; `channelBypassProcessing` true = processing off).
    switch("channelBypassProcessing"),
    switch("channelAdvancedProcessing"),
    switch("hpfOn"),
    switch("noiseGateOn"),
    switch("compressorOn"),
    switch("deesserOn"),
    switch("eqOn"),
    switch("eqLowOn"),
    switch("eqMidOn"),
    switch("eqHighOn"),
    switch("aphexOn"),
    level("hpfFrequency", LOW_HZ),
    level("hpfSlope", Scale::Slope),
    level("noiseGateThreshold", DB_THRESHOLD),
    level(
        "noiseGateAttack",
        Scale::Log {
            base: 0.1,
            ratio: 10_000.0,
            unit: "ms",
        },
    ),
    level("noiseGateHold", SLOW_MS),
    level("noiseGateRelease", SLOW_MS),
    level("noiseGateRange", Scale::GateRange),
    level("noiseGateHysteresis", Scale::Plain),
    level("compressorThreshold", DB_THRESHOLD),
    level(
        "compressorRatio",
        Scale::Square {
            from: 1.5,
            span: 3.0,
            unit: ":1",
        },
    ),
    level("compressorAttack", FAST_MS),
    level(
        "compressorRelease",
        Scale::Log {
            base: 5.0,
            ratio: 40.0,
            unit: "ms",
        },
    ),
    level("compressorGain", DB_MAKEUP),
    level("deesserThreshold", DB_THRESHOLD),
    level(
        "deesserFrequency",
        Scale::Log {
            base: 1000.0,
            ratio: 8.0,
            unit: "Hz",
        },
    ),
    level(
        "deesserRatio",
        Scale::Square {
            from: 1.0,
            span: 9.0,
            unit: ":1",
        },
    ),
    level("deesserAttack", FAST_MS),
    level("deesserRelease", SLOW_MS),
    level("deesserGain", DB_MAKEUP),
    level("eqLowShelf", LOW_HZ),
    level("eqLowGain", DB_EQ_GAIN),
    level(
        "eqMidBell",
        Scale::Square {
            from: 200.0,
            span: 1800.0,
            unit: "Hz",
        },
    ),
    level("eqMidGain", DB_EQ_GAIN),
    level(
        "eqHighBell",
        Scale::Square {
            from: 2000.0,
            span: 10_000.0,
            unit: "Hz",
        },
    ),
    level("eqHighGain", DB_EQ_GAIN),
    level(
        "aphexAETune",
        Scale::Square {
            from: 600.0,
            span: 4400.0,
            unit: "Hz",
        },
    ),
    level("aphexAEMix", PERCENT),
    level(
        "aphexBBTune",
        Scale::Square {
            from: 60.0,
            span: 252.0,
            unit: "Hz",
        },
    ),
    level("aphexBBDrive", PERCENT),
    level("channelDepth", Scale::Unknown),
    level("channelSparkle", Scale::Unknown),
    level("channelPunch", Scale::Unknown),
];

/// The setting written as `property`, if the host may write it.
#[must_use]
pub fn setting(property: &str) -> Option<&'static Setting> {
    SETTINGS.iter().find(|setting| setting.property == property)
}

/// One knob step on the board.
const STEP: f64 = 0.01;
/// How far a computed raw value may stray outside 0–1 from rounding alone.
const SLACK: f64 = 1e-9;

/// Rounds to the nearest knob step, as the app does.
fn to_step(raw: f64) -> f64 {
    (raw / STEP).round() * STEP
}

/// The value as the app puts it on the wire: a float widened to a double
/// (0.8 is sent as 0.800000011920929).
#[must_use]
pub fn on_wire(raw: f64) -> f64 {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the app sends single-precision values: the narrowing is the point"
    )]
    let single = raw as f32;
    f64::from(single)
}

/// Why a value in a unit cannot be written.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum UnitError {
    /// No formula is established for this setting.
    #[error("no established unit for this setting: give the raw value (0 to 1) with --raw")]
    NoFormula,
    /// The value is outside what the setting can take.
    #[error("{value} is outside {min} to {max}")]
    OutOfRange {
        /// The value given.
        value: f64,
        /// Lowest value.
        min: String,
        /// Highest value.
        max: String,
    },
}

impl Scale {
    /// What the screen shows for raw value `raw`: settings with a linear
    /// formula show the nearest step, the others the exact value.
    #[must_use]
    pub fn to_unit(self, raw: f64) -> Option<f64> {
        match self {
            Self::Linear { from, span, .. } => Some(from + span * to_step(raw)),
            Self::Square { from, span, .. } => Some(span.mul_add(raw * raw, from)),
            Self::Log { base, ratio, .. } => Some(base * ratio.powf(raw)),
            Self::GateRange => Some(-100.0 * (1.0 - (1.0 - raw).max(0.0).sqrt())),
            Self::Slope => Some(18.0f64.mul_add(raw, 6.0)),
            Self::Plain => Some(raw),
            Self::Unknown => None,
        }
    }

    /// The raw value to write for `value` given in the screen's unit,
    /// rounded to a knob step (or to one of the four slopes), before
    /// [`on_wire`].
    ///
    /// # Errors
    ///
    /// [`UnitError::NoFormula`] for [`Scale::Unknown`],
    /// [`UnitError::OutOfRange`] for a value the setting cannot take.
    pub fn to_raw(self, value: f64) -> Result<f64, UnitError> {
        let raw = match self {
            Self::Linear { from, span, .. } => (value - from) / span,
            Self::Square { from, span, .. } => {
                let squared = (value - from) / span;
                if squared < -SLACK {
                    f64::NAN
                } else {
                    squared.max(0.0).sqrt()
                }
            }
            Self::Log { base, ratio, .. } if value > 0.0 => (value / base).ln() / ratio.ln(),
            Self::Log { .. } => f64::NAN,
            Self::GateRange => {
                let root = 1.0 + value / 100.0;
                if root < -SLACK {
                    f64::NAN
                } else {
                    1.0 - root * root
                }
            }
            Self::Slope => {
                return [6.0, 12.0, 18.0, 24.0]
                    .iter()
                    .zip([0.0, 1.0 / 3.0, 2.0 / 3.0, 1.0])
                    .find_map(|(slope, raw)| ((value - slope).abs() < 1e-6).then_some(raw))
                    .ok_or_else(|| self.out_of_range(value));
            }
            Self::Plain => value,
            Self::Unknown => return Err(UnitError::NoFormula),
        };
        // Also rejects NaN.
        if !(-SLACK..=1.0 + SLACK).contains(&raw) {
            return Err(self.out_of_range(value));
        }
        Ok(to_step(raw.clamp(0.0, 1.0)))
    }

    fn out_of_range(self, value: f64) -> UnitError {
        let ends = [self.to_unit(0.0), self.to_unit(1.0)];
        let [Some(at_zero), Some(at_one)] = ends else {
            return UnitError::NoFormula;
        };
        UnitError::OutOfRange {
            value,
            min: self.format(at_zero.min(at_one)),
            max: self.format(at_zero.max(at_one)),
        }
    }

    /// A value in this scale's unit, as text.
    #[must_use]
    pub fn format(self, value: f64) -> String {
        match self {
            Self::Linear { unit: "%", .. } => format!("{value:.0} %"),
            Self::Square { unit: ":1", .. } => format!("{value:.1}:1"),
            Self::Linear { unit, .. } | Self::Square { unit, .. } | Self::Log { unit, .. } => {
                if unit == "ms" && value < 10.0 {
                    format!("{value:.2} {unit}")
                } else {
                    format!("{value:.1} {unit}")
                }
            }
            Self::GateRange => format!("{value:.0} dB"),
            Self::Slope => format!("{value:.0} dB/Oct"),
            Self::Plain | Self::Unknown => format!("{value:.2}"),
        }
    }
}

/// A write checked against the board's current state.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// The message to send.
    pub message: Message,
    /// The value in the current state, to show and to go back to.
    pub before: Var,
}

/// Why a write is refused (W2 to W4 of `05-Etats-et-flux` § 7 bis).
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum Refusal {
    /// W3: not in [`SETTINGS`].
    #[error("`{0}` is not a setting rcp2ctl writes")]
    NotSupported(String),
    /// W2: no `CHANNEL` node at that index.
    #[error("no channel strip at tree index {0} in the board's current state")]
    NoStrip(usize),
    /// W3: a strip without a source, or one whose role is unknown.
    #[error("the strip at tree index {0} is not one rcp2ctl writes (no source, or unknown role)")]
    StripNotWritable(usize),
    /// W2: the strip is fed by another source than the one asked for.
    #[error("the strip at tree index {index} is now fed by another source: check `rcp2ctl board`")]
    SourceChanged {
        /// Tree index of the strip.
        index: usize,
    },
    /// W2: D-017, only a property present in the current state is written.
    #[error("the strip has no `{0}` in the board's current state")]
    Absent(String),
    /// W4: the value is not of the property's type.
    #[error("`{0}` takes a value of another type")]
    WrongType(String),
    /// W4: a level outside 0 to 1.
    #[error("raw value {0} is outside 0 to 1")]
    OutOfRange(f64),
}

/// `channelInputSource` of the strip whose role is unknown (node 259 on
/// firmware 1.7.6, written by the app when a strip's page opens): never
/// written by us.
const UNKNOWN_ROLE_SOURCE: i32 = 9;
/// Its tree index on firmware 1.7.6.
const UNKNOWN_ROLE_INDEX: usize = 259;

/// Checks writing `value` to `property` of the strip at tree index `index`,
/// fed by source `source`, against the board's current state `root`.
///
/// # Errors
///
/// A [`Refusal`] naming the rule that refuses it.
pub fn plan(
    root: &Node,
    index: usize,
    source: i32,
    property: &str,
    value: WriteValue,
) -> Result<Plan, Refusal> {
    let setting = setting(property).ok_or_else(|| Refusal::NotSupported(property.to_owned()))?;
    let strip = root
        .children
        .get(index)
        .filter(|node| node.name == "CHANNEL")
        .ok_or(Refusal::NoStrip(index))?;
    let Some(Var::Int(actual)) = strip.property("channelInputSource") else {
        return Err(Refusal::StripNotWritable(index));
    };
    if *actual < 0 || *actual == UNKNOWN_ROLE_SOURCE || index == UNKNOWN_ROLE_INDEX {
        return Err(Refusal::StripNotWritable(index));
    }
    if *actual != source {
        return Err(Refusal::SourceChanged { index });
    }
    let before = strip
        .property(property)
        .ok_or_else(|| Refusal::Absent(property.to_owned()))?;
    match (setting.kind, before, &value) {
        (Kind::Switch, Var::Bool(_), WriteValue::Bool(_)) => {}
        (Kind::Level(_), Var::Double(_), WriteValue::Double(raw)) => {
            if !(0.0..=1.0).contains(raw) {
                return Err(Refusal::OutOfRange(*raw));
            }
        }
        _ => return Err(Refusal::WrongType(property.to_owned())),
    }
    Ok(Plan {
        message: Message::SetProperty {
            path: vec![index],
            name: property.to_owned(),
            value,
        },
        before: before.clone(),
    })
}

/// Whether the value read back is the one written: the board keeps single
/// precision, so levels are compared to well within a knob step.
#[must_use]
pub fn same_value(written: &WriteValue, read: &Var) -> bool {
    match (written, read) {
        (WriteValue::Bool(written), Var::Bool(read)) => written == read,
        (WriteValue::Double(written), Var::Double(read)) => (written - read).abs() < STEP / 100.0,
        (WriteValue::Int(written), Var::Int(read)) => written == read,
        (WriteValue::String(written), Var::String(read)) => written == read,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Kind, Plan, Refusal, SETTINGS, Scale, UnitError, on_wire, plan, same_value, setting,
    };
    use crate::tree::{Node, Var};
    use crate::write::{Message, WriteValue};

    fn scale(property: &str) -> Scale {
        match setting(property).unwrap().kind {
            Kind::Level(scale) => scale,
            Kind::Switch => panic!("{property} is a switch"),
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    /// W5: every measured point of `01-Etat-de-lart` read back.
    #[test]
    fn w5_units_match_the_measured_points() {
        let points = [
            ("eqHighGain", 0.59, 2.2),
            ("eqMidGain", 0.453_125, -1.2),
            ("noiseGateThreshold", 0.396_67, -36.0),
            ("compressorRatio", 0.5, 2.25),
            ("hpfFrequency", 1.0, 200.0),
            ("eqHighBell", 0.89, 9921.0),
            ("noiseGateHold", 0.52, 340.4),
            ("noiseGateRange", 0.51, -30.0),
            ("noiseGateRange", 1.0, -100.0),
            ("compressorAttack", 0.5, 1.0),
            ("deesserFrequency", 0.7559, 4815.8),
            ("aphexBBDrive", 0.67, 67.0),
            ("hpfSlope", 1.0 / 3.0, 12.0),
            ("noiseGateHysteresis", 0.2, 0.2),
        ];
        for (property, raw, shown) in points {
            let shown: f64 = shown;
            let unit = scale(property).to_unit(raw).unwrap();
            // The screen's last digit, or 0.01 % for the large frequencies.
            let tolerance = 0.06_f64.max(shown.abs() * 1e-4);
            assert!((unit - shown).abs() < tolerance, "{property} {raw}: {unit}");
        }
    }

    #[test]
    fn w5_a_value_in_units_becomes_the_nearest_step() {
        // +6.7 dB: 0.7792 → 0.78; +7 dB: 0.7917 → 0.79.
        assert!(close(scale("eqHighGain").to_raw(6.7).unwrap(), 0.78));
        assert!(close(scale("eqHighGain").to_raw(7.0).unwrap(), 0.79));
        assert!(close(scale("hpfFrequency").to_raw(200.0).unwrap(), 1.0));
        assert!(close(scale("hpfFrequency").to_raw(20.0).unwrap(), 0.0));
        assert!(close(
            scale("compressorRelease").to_raw(21.1).unwrap(),
            0.39
        ));
        assert!(close(scale("noiseGateRange").to_raw(-30.0).unwrap(), 0.51));
        assert!(close(scale("noiseGateRange").to_raw(0.0).unwrap(), 0.0));
        assert!(close(
            scale("noiseGateHysteresis").to_raw(0.2).unwrap(),
            0.2
        ));
        // Slopes are four values, not steps.
        assert!(close(scale("hpfSlope").to_raw(18.0).unwrap(), 2.0 / 3.0));
        assert!(matches!(
            scale("hpfSlope").to_raw(15.0),
            Err(UnitError::OutOfRange { .. })
        ));
    }

    #[test]
    fn w5_every_scale_goes_back_and_forth() {
        for setting in SETTINGS {
            let Kind::Level(scale) = setting.kind else {
                continue;
            };
            if matches!(scale, Scale::Unknown | Scale::Slope) {
                continue;
            }
            for step in 0..=100 {
                let raw = f64::from(step) / 100.0;
                let back = scale.to_raw(scale.to_unit(raw).unwrap()).unwrap();
                assert!(close(back, raw), "{}: {raw} → {back}", setting.property);
            }
        }
    }

    #[test]
    fn w5_values_out_of_range_or_without_a_formula_are_refused() {
        let refused = scale("eqHighGain").to_raw(13.0);
        assert_eq!(
            refused,
            Err(UnitError::OutOfRange {
                value: 13.0,
                min: "-12.0 dB".to_owned(),
                max: "12.0 dB".to_owned(),
            })
        );
        assert!(scale("hpfFrequency").to_raw(10.0).is_err());
        assert!(scale("compressorAttack").to_raw(0.0).is_err());
        assert!(scale("compressorAttack").to_raw(f64::NAN).is_err());
        assert!(scale("noiseGateRange").to_raw(5.0).is_err());
        assert!(scale("noiseGateRange").to_raw(-101.0).is_err());
        assert_eq!(scale("channelPunch").to_raw(0.5), Err(UnitError::NoFormula));
    }

    #[test]
    fn values_go_on_the_wire_as_the_app_sends_them() {
        // The app's EQ High Gain write of 0.79 (see `write` tests).
        assert_eq!(on_wire(0.79).to_bits(), 0x3FE9_47AE_2000_0000);
    }

    #[test]
    fn units_are_shown_as_on_the_screen() {
        assert_eq!(scale("eqHighGain").format(-1.2), "-1.2 dB");
        assert_eq!(scale("compressorAttack").format(0.69), "0.69 ms");
        assert_eq!(scale("compressorRatio").format(3.0), "3.0:1");
        assert_eq!(scale("aphexAEMix").format(72.0), "72 %");
        assert_eq!(scale("hpfSlope").format(12.0), "12 dB/Oct");
    }

    // W2 to W4: a write checked against the current state.

    const MIC_1: usize = 2;

    fn board() -> Node {
        let strip = |source: i32| Node {
            name: "CHANNEL".to_owned(),
            properties: vec![
                ("channelInputSource".to_owned(), Var::Int(source)),
                ("eqHighGain".to_owned(), Var::Double(0.79)),
                ("hpfOn".to_owned(), Var::Bool(true)),
            ],
            children: vec![],
        };
        let mut root = Node {
            name: "ROOT".to_owned(),
            ..Node::default()
        };
        root.children.push(Node {
            name: "SYSTEM".to_owned(),
            properties: vec![("eqHighGain".to_owned(), Var::Double(0.5))],
            children: vec![],
        });
        root.children.push(strip(-1));
        root.children.push(strip(0));
        root.children.push(strip(9));
        root
    }

    #[test]
    fn w6_a_valid_write_is_one_property_message() {
        let planned = plan(&board(), MIC_1, 0, "eqHighGain", WriteValue::Double(0.78));
        assert_eq!(
            planned,
            Ok(Plan {
                message: Message::SetProperty {
                    path: vec![MIC_1],
                    name: "eqHighGain".to_owned(),
                    value: WriteValue::Double(0.78),
                },
                before: Var::Double(0.79),
            })
        );
        assert!(plan(&board(), MIC_1, 0, "hpfOn", WriteValue::Bool(false)).is_ok());
    }

    #[test]
    fn w2_an_unknown_strip_or_an_absent_setting_is_refused() {
        let level = WriteValue::Double(0.5);
        assert_eq!(
            plan(&board(), 9, 0, "eqHighGain", level.clone()),
            Err(Refusal::NoStrip(9))
        );
        // SYSTEM is not a strip.
        assert_eq!(
            plan(&board(), 0, 0, "eqHighGain", level.clone()),
            Err(Refusal::NoStrip(0))
        );
        assert_eq!(
            plan(&board(), MIC_1, 7, "eqHighGain", level.clone()),
            Err(Refusal::SourceChanged { index: MIC_1 })
        );
        assert_eq!(
            plan(&board(), MIC_1, 0, "eqMidGain", level),
            Err(Refusal::Absent("eqMidGain".to_owned()))
        );
    }

    #[test]
    fn w3_settings_and_strips_outside_the_list_are_refused() {
        for property in [
            "inputMicrophoneGain",
            "channelOutputMute",
            "mixMute",
            "eqHighQ",
            "channelCurrentFxPreset",
            "EQHIGHGAIN",
        ] {
            assert_eq!(
                plan(&board(), MIC_1, 0, property, WriteValue::Double(0.5)),
                Err(Refusal::NotSupported(property.to_owned()))
            );
        }
        // An empty strip, and the one of unknown role.
        for (index, source) in [(1, -1), (3, 9)] {
            assert_eq!(
                plan(&board(), index, source, "hpfOn", WriteValue::Bool(true)),
                Err(Refusal::StripNotWritable(index))
            );
        }
        let mut root = board();
        root.children.resize(260, Node::default());
        root.children[259] = root.children[MIC_1].clone();
        assert_eq!(
            plan(&root, 259, 0, "hpfOn", WriteValue::Bool(true)),
            Err(Refusal::StripNotWritable(259))
        );
    }

    #[test]
    fn w4_a_value_of_another_type_or_out_of_range_is_refused() {
        assert_eq!(
            plan(&board(), MIC_1, 0, "hpfOn", WriteValue::Double(1.0)),
            Err(Refusal::WrongType("hpfOn".to_owned()))
        );
        assert_eq!(
            plan(&board(), MIC_1, 0, "eqHighGain", WriteValue::Bool(true)),
            Err(Refusal::WrongType("eqHighGain".to_owned()))
        );
        // A switch in the list that the state holds as a number.
        let mut root = board();
        root.children[MIC_1].properties[2].1 = Var::Int(1);
        assert_eq!(
            plan(&root, MIC_1, 0, "hpfOn", WriteValue::Bool(true)),
            Err(Refusal::WrongType("hpfOn".to_owned()))
        );
        for raw in [-0.01, 1.01, f64::NAN] {
            assert!(matches!(
                plan(&board(), MIC_1, 0, "eqHighGain", WriteValue::Double(raw)),
                Err(Refusal::OutOfRange(_))
            ));
        }
        assert!(plan(&board(), MIC_1, 0, "eqHighGain", WriteValue::Double(1.0)).is_ok());
        assert!(plan(&board(), MIC_1, 0, "eqHighGain", WriteValue::Double(0.0)).is_ok());
    }

    #[test]
    fn w6_the_value_read_back_is_compared_within_a_fraction_of_a_step() {
        let written = WriteValue::Double(on_wire(0.78));
        assert!(same_value(&written, &Var::Double(0.780_001)));
        assert!(!same_value(&written, &Var::Double(0.79)));
        // Half a step off is another value.
        assert!(!same_value(&written, &Var::Double(0.785)));
        assert!(!same_value(&written, &Var::Bool(true)));
        assert!(same_value(&WriteValue::Bool(false), &Var::Bool(false)));
        assert!(!same_value(&WriteValue::Bool(false), &Var::Bool(true)));
    }
}
