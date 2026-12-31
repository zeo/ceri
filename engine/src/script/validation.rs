// what a form control says is wrong with its value

use super::input_time::TimeKind;
use super::*;

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

// a limit of a date or time control the way it is shown to the person who fills it in
fn shown_time(kind: TimeKind, number: f64) -> String {
    let text = kind.serialize(number).unwrap_or_default();
    let day = |text: &str| match text.splitn(3, '-').collect::<Vec<_>>()[..] {
        [year, month, day] => format!("{month}/{day}/{year}"),
        _ => text.to_string(),
    };
    let clock = |text: &str| {
        let (hour, rest) = text.split_once(':').unwrap_or((text, "00"));
        let hour = hour.parse::<u32>().unwrap_or_default();
        let half = if hour < 12 { "AM" } else { "PM" };
        format!("{:02}:{rest} {half}", (hour + 11) % 12 + 1)
    };
    match kind {
        TimeKind::Date => day(&text),
        TimeKind::Time => clock(&text),
        TimeKind::Local => {
            let (date, time) = text.split_once('T').unwrap_or((&text, "00:00"));
            format!("{}, {}", day(date), clock(time))
        }
        TimeKind::Month => {
            let (year, month) = text.rsplit_once('-').unwrap_or((&text, "01"));
            let month = month.parse::<usize>().unwrap_or(1);
            format!("{} {year}", MONTHS[(month - 1) % 12])
        }
        TimeKind::Week => {
            let (year, week) = text.rsplit_once("-W").unwrap_or((&text, "01"));
            format!("Week {week}, {year}")
        }
    }
}

fn email_message(address: &str) -> String {
    if address.is_empty() {
        return "Please enter a non-empty email address.".to_string();
    }
    let Some((local, domain)) = address.split_once('@') else {
        return format!(
            "Please include an '@' in the email address. '{address}' is missing an '@'."
        );
    };
    if local.is_empty() {
        return format!("Please enter a part followed by '@'. '{address}' is incomplete.");
    }
    if domain.is_empty() {
        return format!("Please enter a part following '@'. '{address}' is incomplete.");
    }
    let in_local = |character: char| {
        character.is_ascii_alphanumeric() || ".!#$%&'*+/=?^_`{|}~-".contains(character)
    };
    if let Some(wrong) = local.chars().find(|&character| !in_local(character)) {
        return format!("A part followed by '@' should not contain the symbol '{wrong}'.");
    }
    let in_domain = |character: char| character.is_ascii_alphanumeric() || ".-".contains(character);
    if let Some(wrong) = domain.chars().find(|&character| !in_domain(character)) {
        return format!("A part following '@' should not contain the symbol '{wrong}'.");
    }
    if domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") {
        return format!("'.' is used at a wrong position in '{domain}'.");
    }
    "Please enter an email address.".to_string()
}

impl ScriptRuntime {
    pub(super) fn validation_message(&self, node: NodeId) -> String {
        let flags = self.constraint_flags(node);
        if self.is_form_associated(node) {
            return match self.internals.get(&node) {
                Some(internals) if !flags.valid() => internals.message.clone(),
                _ => String::new(),
            };
        }
        if flags.custom_error {
            return self.custom_validity.get(&node).cloned().unwrap_or_default();
        }
        let (tag, kind, multiple) = {
            let document = self.document.borrow();
            let Some(element) = document.element(node) else {
                return String::new();
            };
            let kind = match element.name.as_str() {
                "input" => interfaces::input_type(element.attr("type")),
                _ => "",
            };
            let multiple = element.attr("multiple").is_some();
            (element.name.clone(), kind, multiple)
        };
        let value = self.submitted_value(node).unwrap_or_default();
        if flags.value_missing {
            return match (tag.as_str(), kind) {
                ("select", _) => "Please select an item in the list.",
                (_, "checkbox") => "Please check this box if you want to proceed.",
                (_, "radio") => "Please select one of these options.",
                (_, "file") if multiple => "Please select one or more files.",
                (_, "file") => "Please select a file.",
                _ => "Please fill out this field.",
            }
            .to_string();
        }
        if flags.type_mismatch {
            if kind != "email" {
                return "Please enter a URL.".to_string();
            }
            let wrong = match multiple {
                true => value
                    .split(',')
                    .map(str::trim)
                    .find(|address| !valid_email_value(address, false)),
                false => None,
            };
            return email_message(wrong.unwrap_or(&value));
        }
        if flags.pattern_mismatch {
            return "Please match the requested format.".to_string();
        }
        if flags.too_long || flags.too_short {
            let (name, more) = match flags.too_long {
                true => ("maxlength", "shorten this text to"),
                false => ("minlength", "lengthen this text to"),
            };
            let limit = self
                .control_length_attribute(node, name)
                .unwrap_or_default();
            let bound = if flags.too_long { "less" } else { "more" };
            let length = utf16_len(&value);
            let plural = if length == 1 { "" } else { "s" };
            return format!(
                "Please {more} {limit} characters or {bound} (you are currently using {length} character{plural})."
            );
        }
        if flags.bad_input {
            return "Please enter a number.".to_string();
        }
        self.limit_message(node, &flags, &value)
    }

    // what is wrong with a number, date or time that its min, max or step refuses
    fn limit_message(&self, node: NodeId, flags: &ConstraintFlags, value: &str) -> String {
        let (step, min, max, base) = self.step_rules(node);
        let kind = self.time_kind(node);
        let shown = |number: f64| match kind {
            Some(kind) => shown_time(kind, number),
            None => crate::range::serialize(number),
        };
        if flags.range_underflow || flags.range_overflow {
            return match (min, max) {
                (Some(min), Some(max)) if min == max => format!("Value must be {}.", shown(min)),
                (Some(min), Some(max)) if min > max && kind == Some(TimeKind::Time) => {
                    format!("Value must be between {} and {}.", shown(min), shown(max))
                }
                (Some(min), Some(max)) if min > max && kind.is_some() => format!(
                    "Minimum date ({}) must come before maximum date ({}).",
                    shown(min),
                    shown(max)
                ),
                (Some(min), Some(max)) if min > max => format!(
                    "The minimum value ({}) must be less than the maximum value ({}).",
                    shown(min),
                    shown(max)
                ),
                (Some(min), _) if flags.range_underflow && kind.is_some() => {
                    format!("Value must be {} or later.", shown(min))
                }
                (Some(min), _) if flags.range_underflow => {
                    format!("Value must be greater than or equal to {}.", shown(min))
                }
                (_, Some(max)) if kind.is_some() => {
                    format!("Value must be {} or earlier.", shown(max))
                }
                (_, max) => format!(
                    "Value must be less than or equal to {}.",
                    shown(max.unwrap_or_default())
                ),
            };
        }
        let number = match kind {
            Some(kind) => kind.parse(value),
            None => value.parse::<f64>().ok(),
        };
        let (true, Some(step), Some(number)) = (flags.step_mismatch, step, number) else {
            return String::new();
        };
        let below = base + ((number - base) / step).floor() * step;
        let near = [below, below + step]
            .into_iter()
            .filter(|&near| min.is_none_or(|min| near >= min) && max.is_none_or(|max| near <= max));
        match near.map(shown).collect::<Vec<_>>().as_slice() {
            [low, high] => format!(
                "Please enter a valid value. The two nearest valid values are {low} and {high}."
            ),
            [only] => format!("Please enter a valid value. The nearest valid value is {only}."),
            _ => "Please enter a valid value.".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_control_says_what_is_wrong_with_its_value() {
        let document = crate::dom::Document::parse("<div id=host></div>").unwrap();
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        let mut says = |markup: &str| {
            runtime
                .eval_script_value(&format!(
                    "host.innerHTML = `{markup}`; host.firstChild.validationMessage"
                ))
                .unwrap()
                .string_value()
        };
        for (markup, message) in [
            ("<input required>", "Please fill out this field."),
            (
                "<input type=checkbox required>",
                "Please check this box if you want to proceed.",
            ),
            (
                "<select required><option value=''>x</select>",
                "Please select an item in the list.",
            ),
            (
                "<input type=email value=a>",
                "Please include an '@' in the email address. 'a' is missing an '@'.",
            ),
            (
                "<input type=email value='a@'>",
                "Please enter a part following '@'. 'a@' is incomplete.",
            ),
            (
                "<input type=email value='a@b..c'>",
                "'.' is used at a wrong position in 'b..c'.",
            ),
            (
                "<input type=email multiple value='a@b,c'>",
                "Please include an '@' in the email address. 'c' is missing an '@'.",
            ),
            ("<input type=url value=x>", "Please enter a URL."),
            (
                "<input pattern=a value=b>",
                "Please match the requested format.",
            ),
            (
                "<input type=number min=5 value=3>",
                "Value must be greater than or equal to 5.",
            ),
            (
                "<input type=number max=5.5 value=7>",
                "Value must be less than or equal to 5.5.",
            ),
            (
                "<input type=number min=5 max=5 value=7>",
                "Value must be 5.",
            ),
            (
                "<input type=number min=0 step=10 value=8>",
                "Please enter a valid value. The two nearest valid values are 0 and 10.",
            ),
            (
                "<input type=number min=5 max=12 step=10 value=8>",
                "Please enter a valid value. The nearest valid value is 5.",
            ),
            (
                "<input type=date min=2020-01-05 value=2020-01-01>",
                "Value must be 01/05/2020 or later.",
            ),
            (
                "<input type=time max=13:00 value=14:00>",
                "Value must be 01:00 PM or earlier.",
            ),
            (
                "<input type=month min=2020-03 value=2020-01>",
                "Value must be March 2020 or later.",
            ),
            (
                "<input type=week max=2020-W10 value=2021-W05>",
                "Value must be Week 10, 2020 or earlier.",
            ),
            ("<input required disabled>", ""),
            ("<input value=x required>", ""),
        ] {
            assert_eq!(says(markup), message, "{markup}");
        }
    }
}
