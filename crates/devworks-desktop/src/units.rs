//! Numbers a person reads and types in readable units. The stored unit never changes: what is
//! shown is always exactly the stored value, and an entry that is not a whole number of the
//! stored unit is refused instead of rounded.
use crate::{theme, widgets};
use eframe::egui::{self, Align, Layout, Ui};

/// What a stored whole number counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Measure {
    /// Things of one kind, named in the plural ("rounds"); empty for a plain number.
    Count(&'static str),
    Milliseconds,
    Seconds,
    Bytes,
}

const TIME: [(&str, i64); 5] = [
    ("milliseconds", 1),
    ("seconds", 1_000),
    ("minutes", 60_000),
    ("hours", 3_600_000),
    ("days", 86_400_000),
];
const SECONDS: [(&str, i64); 4] = [
    ("seconds", 1),
    ("minutes", 60),
    ("hours", 3_600),
    ("days", 86_400),
];
const SIZE: [(&str, i64); 4] = [
    ("bytes", 1),
    ("KiB", 1 << 10),
    ("MiB", 1 << 20),
    ("GiB", 1 << 30),
];

impl Measure {
    /// The units to choose from, the stored one first, each with how many stored units it holds.
    fn units(self) -> &'static [(&'static str, i64)] {
        match self {
            Self::Count(_) => &[],
            Self::Milliseconds => &TIME,
            Self::Seconds => &SECONDS,
            Self::Bytes => &SIZE,
        }
    }
    fn factor(self, unit: usize) -> i64 {
        self.units().get(unit).map_or(1, |u| u.1)
    }
    /// The largest unit `value` is a whole number of.
    fn best(self, value: i64) -> usize {
        let units = self.units();
        units
            .iter()
            .rposition(|(_, n)| value % n == 0)
            .unwrap_or_default()
    }
    fn show(self, value: i64) -> String {
        let unit = self.best(value);
        let n = value / self.factor(unit);
        let name = match self {
            Self::Count(name) => name,
            _ => self.units()[unit].0,
        };
        let number = widgets::grouped(&n.to_string());
        match name {
            "" => number,
            // Units are named in the plural; symbols such as "% full" have no singular.
            _ if n == 1 && name.ends_with('s') => format!("{number} {}", &name[..name.len() - 1]),
            _ if name.starts_with('%') => format!("{number}{name}"),
            _ => format!("{number} {name}"),
        }
    }
    /// The values a person may enter, in words.
    pub fn range(self, min: i64, max: i64) -> String {
        // Two counts share their unit: "1 to 20 rounds".
        match self {
            _ if max == i64::MAX => format!("{} or more", self.show(min)),
            Self::Count(_) => format!(
                "{} to {}",
                widgets::grouped(&min.to_string()),
                self.show(max)
            ),
            _ => format!("{} to {}", self.show(min), self.show(max)),
        }
    }
}

/// One number setting: what it counts, and what 0 means where 0 is not a quantity ("No limit").
/// Such a 0 is an empty field that says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Number {
    pub measure: Measure,
    pub zero: Option<&'static str>,
}
impl Number {
    pub const fn of(measure: Measure) -> Self {
        Self {
            measure,
            zero: None,
        }
    }
    /// `value` in words, such as "15 minutes" or "No limit".
    pub fn show(self, value: i64) -> String {
        match self.zero {
            Some(words) if value == 0 => words.to_owned(),
            _ => self.measure.show(value),
        }
    }
    pub fn entry(self, value: i64) -> Entry {
        let mut entry = Entry::of(self.measure, value);
        if value == 0 && self.zero.is_some() {
            entry.text.clear();
        }
        entry
    }
    /// The stored value `entry` means, or what to type instead.
    pub fn value(self, entry: &Entry) -> Result<i64, String> {
        if self.zero.is_some() && entry.text.trim().is_empty() {
            return Ok(0);
        }
        entry.value(self.measure)
    }
}

/// What a person typed for a number, with the unit chosen for it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Entry {
    pub text: String,
    unit: usize,
}
impl Entry {
    /// The exact stored value.
    fn of(measure: Measure, value: i64) -> Self {
        let unit = measure.best(value);
        Self {
            text: (value / measure.factor(unit)).to_string(),
            unit,
        }
    }
    /// What [`Entry::draft`] wrote.
    pub fn restore(measure: Measure, draft: &str) -> Self {
        let named = measure
            .units()
            .iter()
            .enumerate()
            .find_map(|(unit, (name, _))| {
                Some((unit, draft.strip_suffix(name)?.strip_suffix(' ')?))
            });
        let (unit, text) = named.unwrap_or((0, draft));
        Self {
            text: text.to_owned(),
            unit,
        }
    }
    /// An entry that is not a value, as text that keeps what was typed and its unit.
    pub fn draft(&self, measure: Measure) -> String {
        match measure.units().get(self.unit) {
            Some((name, _)) => format!("{} {name}", self.text),
            None => self.text.clone(),
        }
    }
    /// The stored value this entry means, or what to type instead.
    fn value(&self, measure: Measure) -> Result<i64, String> {
        let example = if measure.units().is_empty() {
            "Enter a whole number."
        } else {
            "Enter a number, such as 2 or 1.5."
        };
        let text = self.text.trim();
        let (whole, part) = text.split_once('.').unwrap_or((text, ""));
        let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        let part = part.trim_end_matches('0');
        if (whole.is_empty() && part.is_empty()) || !digits(whole) || !digits(part) {
            return Err(example.into());
        }
        let factor = i128::from(measure.factor(self.unit));
        let too_large = || "This number is too large.".to_owned();
        let number = |s: &str| {
            if s.is_empty() {
                Ok(0)
            } else {
                s.parse::<i128>()
            }
        };
        let whole = number(whole)
            .ok()
            .and_then(|n| n.checked_mul(factor))
            .ok_or_else(too_large)?;
        // The part after the point must come to whole stored units. Every unit has fewer than
        // 31 decimal places at that precision, so a longer part never does.
        let part = match number(part) {
            Ok(0) => Some(0),
            Ok(n) if part.len() <= 30 => {
                let scale = 10_i128.pow(part.len() as u32);
                n.checked_mul(factor)
                    .filter(|n| n % scale == 0)
                    .map(|n| n / scale)
            }
            _ => None,
        };
        let Some(part) = part else {
            return Err(match measure {
                Measure::Count(_) => example.into(),
                _ => {
                    let name = |unit: usize| measure.units().get(unit).map_or("", |u| u.0);
                    let (shown, stored) = (name(self.unit), name(0));
                    format!("{text} {shown} is not a whole number of {stored}.")
                }
            });
        };
        i64::try_from(whole + part).map_err(|_| too_large())
    }
}

/// The room [`editor`] takes: rows put their numbers under each other.
const FIELD: f32 = 100.0;
const UNIT: f32 = 104.0;

/// A number field, `id`, with its unit. Returns whether the entry changed.
pub fn editor(ui: &mut Ui, id: egui::Id, number: Number, entry: &mut Entry, label: &str) -> bool {
    let measure = number.measure;
    let mut changed = false;
    let unit_width = match measure {
        Measure::Count("") => 0.0,
        _ => UNIT + ui.spacing().item_spacing.x,
    };
    let size = egui::vec2(FIELD + unit_width, ui.spacing().interact_size.y);
    ui.allocate_ui_with_layout(size, Layout::left_to_right(Align::Center), |ui| {
        ui.set_min_width(size.x);
        let r = ui.add(
            egui::TextEdit::singleline(&mut entry.text)
                .id(id)
                .hint_text(number.zero.unwrap_or_default())
                .align(egui::Align2::RIGHT_CENTER)
                .desired_width(FIELD - 2.0 * ui.spacing().button_padding.x),
        );
        changed |= r.changed();
        let name = label.to_owned();
        let enabled = r.enabled();
        r.widget_info(move || egui::WidgetInfo::labeled(egui::Role::TextInput, enabled, &name));
        match measure {
            Measure::Count("") => {}
            Measure::Count(name) => {
                ui.label(egui::RichText::new(name).color(theme::MUTED));
            }
            _ => {
                let before = entry.unit;
                let units = measure.units();
                let r = egui::ComboBox::from_id_salt(("unit", label))
                    .width(UNIT)
                    .selected_text(units.get(entry.unit).map_or("", |u| u.0))
                    .show_ui(ui, |ui| {
                        for (i, (name, _)) in units.iter().enumerate() {
                            // The stored unit is listed only for a value no other unit can show.
                            if i > 0 || before == 0 || measure == Measure::Seconds {
                                ui.selectable_value(&mut entry.unit, i, *name);
                            }
                        }
                    })
                    .response;
                let name = format!("Unit of {label}");
                r.widget_info(move || egui::WidgetInfo::labeled(egui::Role::ComboBox, true, &name));
                changed |= entry.unit != before;
            }
        }
    });
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_stored_value_is_shown_and_read_back_exactly() {
        let values = [
            0,
            1,
            999,
            1_000,
            1_023,
            1_024,
            1_025,
            1_500,
            59_999,
            60_000,
            90_000,
            900_000,
            86_400_000,
            67_108_864,
            67_108_865,
            1_073_741_824,
            i64::MAX,
        ];
        for measure in [
            Measure::Count("rounds"),
            Measure::Count(""),
            Measure::Milliseconds,
            Measure::Seconds,
            Measure::Bytes,
        ] {
            for value in values {
                let entry = Entry::of(measure, value);
                assert_eq!(entry.value(measure), Ok(value), "{measure:?} {entry:?}");
            }
        }
    }

    #[test]
    fn values_read_in_the_largest_whole_unit() {
        for (measure, value, shown) in [
            (Measure::Milliseconds, 900_000, "15 minutes"),
            (Measure::Milliseconds, 90_000, "90 seconds"),
            (Measure::Milliseconds, 1_500, "1,500 milliseconds"),
            (Measure::Milliseconds, 86_400_000, "1 day"),
            (Measure::Seconds, 1_800, "30 minutes"),
            (Measure::Bytes, 67_108_864, "64 MiB"),
            (Measure::Bytes, 1_000, "1,000 bytes"),
            (Measure::Count("rounds"), 1, "1 round"),
            (Measure::Count("% full"), 80, "80% full"),
            (Measure::Count(""), 0, "0"),
        ] {
            assert_eq!(measure.show(value), shown);
        }
        assert_eq!(
            Measure::Milliseconds.range(1_000, 120_000),
            "1 second to 2 minutes"
        );
        assert_eq!(Measure::Count("rounds").range(1, 20), "1 to 20 rounds");
        assert_eq!(Measure::Seconds.range(1, i64::MAX), "1 second or more");
    }

    #[test]
    fn a_zero_that_is_not_a_quantity_is_an_empty_field() {
        let number = Number {
            measure: Measure::Bytes,
            zero: Some("No limit"),
        };
        assert_eq!(number.show(0), "No limit");
        assert_eq!(number.show(1_048_576), "1 MiB");
        assert_eq!(number.entry(0).text, "");
        assert_eq!(number.value(&number.entry(0)), Ok(0));
        let plain = Number::of(Measure::Bytes);
        assert!(plain.value(&number.entry(0)).is_err());
    }

    #[test]
    fn an_entry_is_exact_or_refused() {
        let entry = |measure: Measure, text: &str, unit: &str| Entry {
            text: text.into(),
            unit: measure
                .units()
                .iter()
                .position(|u| u.0 == unit)
                .unwrap_or(0),
        };
        for (measure, text, unit, value) in [
            (Measure::Bytes, "1.5", "GiB", 1_610_612_736),
            (Measure::Bytes, " .5 ", "KiB", 512),
            (Measure::Bytes, "2.", "KiB", 2_048),
            (Measure::Milliseconds, "1.50", "seconds", 1_500),
            (Measure::Milliseconds, "0.25", "minutes", 15_000),
            (Measure::Count("rounds"), "3.0", "", 3),
        ] {
            assert_eq!(
                entry(measure, text, unit).value(measure),
                Ok(value),
                "{text} {unit}"
            );
        }
        for (measure, text, unit) in [
            (Measure::Bytes, "1.3", "KiB"),
            (Measure::Seconds, "0.01", "minutes"),
            (Measure::Milliseconds, "0.0001", "seconds"),
            (Measure::Count("rounds"), "1.5", ""),
            (Measure::Bytes, "1,5", "GiB"),
            (Measure::Bytes, "-1", "GiB"),
            (Measure::Bytes, "1e3", "GiB"),
            (Measure::Bytes, "", "GiB"),
            (Measure::Bytes, ".", "GiB"),
            (Measure::Bytes, "9223372036854775807", "GiB"),
            (
                Measure::Bytes,
                "99999999999999999999999999999999999999999",
                "GiB",
            ),
            (
                Measure::Bytes,
                "1.00000000000000000000000000000000000000001",
                "GiB",
            ),
        ] {
            let e = entry(measure, text, unit);
            assert!(e.value(measure).is_err(), "{text} {unit}");
            // What was typed is kept as a draft.
            assert_eq!(Entry::restore(measure, &e.draft(measure)), e);
        }
    }
}
