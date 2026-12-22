//! The `Date` built-in for the native guest.
//!
//! Pure calendar arithmetic over Unix milliseconds, with UTC as the local
//! zone. Covers the ECMA-262 surface page bundles lean on for timestamps and
//! scheduling (Google's reCAPTCHA calls `Date.now`, `getTime`,
//! `getTimezoneOffset`, `getHours`/`setHours` and friends).

use super::builtins::number;
use super::*;
use std::cell::Cell;

const MS_PER_DAY: i64 = 86_400_000;
const MAX_TIME_MS: f64 = 8.64e15;

pub(super) const METHODS: &[&str] = &[
    "getTime",
    "valueOf",
    "getFullYear",
    "getMonth",
    "getDate",
    "getDay",
    "getHours",
    "getMinutes",
    "getSeconds",
    "getMilliseconds",
    "getUTCFullYear",
    "getUTCMonth",
    "getUTCDate",
    "getUTCDay",
    "getUTCHours",
    "getUTCMinutes",
    "getUTCSeconds",
    "getUTCMilliseconds",
    "getTimezoneOffset",
    "setTime",
    "setHours",
    "setMinutes",
    "setSeconds",
    "setMilliseconds",
    "setFullYear",
    "setMonth",
    "setDate",
    "setUTCFullYear",
    "setUTCMonth",
    "setUTCDate",
    "setUTCHours",
    "setUTCMinutes",
    "setUTCSeconds",
    "setUTCMilliseconds",
    "toISOString",
    "toJSON",
    "toUTCString",
    "toString",
    "toDateString",
    "toTimeString",
    "toLocaleString",
    "toLocaleDateString",
    "toLocaleTimeString",
];

pub(super) struct DateState(pub Cell<f64>);

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn clip_time(time: f64) -> f64 {
    if !time.is_finite() || time.abs() > MAX_TIME_MS {
        f64::NAN
    } else {
        time.trunc()
    }
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(f64::NAN, |duration| {
            clip_time(duration.as_secs_f64() * 1000.0)
        })
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 {
        year / 400
    } else {
        (year - 399) / 400
    };
    let yoe = year - era * 400;
    let mp = (month + 9).rem_euclid(12);
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 {
        z / 146_097
    } else {
        (z - 146_096) / 146_097
    };
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if month <= 2 { year + 1 } else { year },
        month,
        day,
    )
}

struct Parts {
    year: i64,
    month: i64,
    day: i64,
    weekday: i64,
    hours: i64,
    minutes: i64,
    seconds: i64,
    millis: i64,
}

fn parts_from_time(time: f64) -> Option<Parts> {
    if !time.is_finite() {
        return None;
    }
    let total = time.trunc() as i64;
    let days = total.div_euclid(MS_PER_DAY);
    let rem = total.rem_euclid(MS_PER_DAY);
    let (year, month, day) = civil_from_days(days);
    Some(Parts {
        year,
        month: month - 1,
        day,
        weekday: (days + 4).rem_euclid(7),
        hours: rem / 3_600_000,
        minutes: (rem / 60_000) % 60,
        seconds: (rem / 1_000) % 60,
        millis: rem % 1_000,
    })
}

fn time_from_parts(
    year: i64,
    month: i64,
    day: i64,
    hours: i64,
    minutes: i64,
    seconds: i64,
    millis: i64,
) -> f64 {
    let total_months = year * 12 + month;
    let y = total_months.div_euclid(12);
    let m = total_months.rem_euclid(12) + 1;
    let days = days_from_civil(y, m, 1) + (day - 1);
    let total = days * MS_PER_DAY
        + hours * 3_600_000
        + minutes * 60_000
        + seconds * 1_000
        + millis;
    clip_time(total as f64)
}

fn state_of(value: &Value) -> Option<Rc<DateState>> {
    let object = value.as_object()?;
    let payload = object.borrow().payload.as_ref().map(Rc::clone)?;
    payload.downcast::<DateState>().ok()
}

pub(super) fn date_value(global: &Value, time: f64) -> Value {
    let value = Value::object("Date");
    if let Some(object) = value.as_object() {
        let mut object = object.borrow_mut();
        object.payload = Some(Rc::new(DateState(Cell::new(clip_time(time)))));
        let prototype = global.get("Date").get("prototype");
        if matches!(prototype, Value::Object(_)) {
            object.prototype = Some(prototype);
        }
    }
    value
}

fn date_time(value: &Value) -> Result<f64, Error> {
    state_of(value)
        .map(|state| state.0.get())
        .ok_or_else(|| Error::type_error("Date receiver is not a Date"))
}

fn set_date_time(value: &Value, time: f64) -> Result<f64, Error> {
    let state = state_of(value).ok_or_else(|| Error::type_error("Date receiver is not a Date"))?;
    let clipped = clip_time(time);
    state.0.set(clipped);
    Ok(clipped)
}

fn int_arg(args: &[Value], index: usize, default: i64) -> i64 {
    match args.get(index) {
        None | Some(Value::Undefined) => default,
        Some(value) => {
            let n = number(value);
            if !n.is_finite() {
                0
            } else {
                n.trunc().clamp(-9e15, 9e15) as i64
            }
        }
    }
}

fn finite_arg(args: &[Value], index: usize, default: f64) -> Option<f64> {
    match args.get(index) {
        None | Some(Value::Undefined) => Some(default),
        Some(value) => {
            let n = number(value);
            n.is_finite().then_some(n)
        }
    }
}

fn digits(bytes: &[u8], at: usize, len: usize) -> Option<i64> {
    let slice = bytes.get(at..at + len)?;
    if !slice.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    std::str::from_utf8(slice).ok()?.parse().ok()
}

fn parse_iso(text: &str) -> Option<f64> {
    let bytes = text.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    let year = digits(bytes, 0, 4)?;
    if bytes.get(4) != Some(&b'-') {
        return None;
    }
    let month = digits(bytes, 5, 2)?;
    if bytes.get(7) != Some(&b'-') {
        return None;
    }
    let day = digits(bytes, 8, 2)?;
    let mut at = 10;
    let mut hours = 0i64;
    let mut minutes = 0i64;
    let mut seconds = 0i64;
    let mut millis = 0i64;
    if bytes.len() > at && matches!(bytes[at], b'T' | b't' | b' ') {
        at += 1;
        hours = digits(bytes, at, 2)?;
        at += 2;
        if bytes.get(at) != Some(&b':') {
            return None;
        }
        at += 1;
        minutes = digits(bytes, at, 2)?;
        at += 2;
        if bytes.get(at) == Some(&b':') {
            at += 1;
            seconds = digits(bytes, at, 2)?;
            at += 2;
            if bytes.get(at) == Some(&b'.') {
                at += 1;
                let start = at;
                while at < bytes.len() && bytes[at].is_ascii_digit() {
                    at += 1;
                }
                let fraction = &text[start..at];
                let mut padded = String::from(fraction);
                while padded.len() < 3 {
                    padded.push('0');
                }
                millis = padded[..3].parse().ok()?;
            }
        }
    }
    let mut offset_minutes = 0i64;
    match bytes.get(at).copied() {
        None => {}
        Some(b'Z') | Some(b'z') if at + 1 == bytes.len() => {}
        Some(sign @ (b'+' | b'-')) if at + 6 == bytes.len() && bytes[at + 3] == b':' => {
            let offset_hours = digits(bytes, at + 1, 2)?;
            let offset_mins = digits(bytes, at + 4, 2)?;
            offset_minutes = offset_hours * 60 + offset_mins;
            if sign == b'+' {
                offset_minutes = -offset_minutes;
            }
        }
        _ => return None,
    }
    let time = time_from_parts(year, month - 1, day, hours, minutes, seconds, millis);
    Some(clip_time(time + (offset_minutes * 60_000) as f64))
}

fn parse_rfc1123(text: &str) -> Option<f64> {
    let rest = text.split_once(',').map_or(text, |(_, rest)| rest);
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    if tokens.len() < 4 {
        return None;
    }
    let day: i64 = tokens[0].parse().ok()?;
    let month = MONTHS
        .iter()
        .position(|name| name.eq_ignore_ascii_case(tokens[1]))? as i64;
    let year: i64 = tokens[2].parse().ok()?;
    let mut parts = tokens[3].split(':');
    let hours: i64 = parts.next()?.parse().ok()?;
    let minutes: i64 = parts.next().unwrap_or("0").parse().ok()?;
    let seconds: i64 = parts.next().unwrap_or("0").parse().ok()?;
    Some(time_from_parts(
        year, month, day, hours, minutes, seconds, 0,
    ))
}

fn parse_date(text: &str) -> f64 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return f64::NAN;
    }
    parse_iso(trimmed)
        .or_else(|| parse_rfc1123(trimmed))
        .unwrap_or(f64::NAN)
}

fn format_utc_string(parts: &Parts) -> String {
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[parts.weekday as usize % 7],
        parts.day,
        MONTHS[parts.month as usize % 12],
        parts.year,
        parts.hours,
        parts.minutes,
        parts.seconds
    )
}

fn format_standard(parts: &Parts) -> String {
    format!(
        "{} {} {:02} {:04} {:02}:{:02}:{:02} GMT+0000 (UTC)",
        WEEKDAYS[parts.weekday as usize % 7],
        MONTHS[parts.month as usize % 12],
        parts.day,
        parts.year,
        parts.hours,
        parts.minutes,
        parts.seconds
    )
}

fn format_date_string(parts: &Parts) -> String {
    format!(
        "{} {} {:02} {:04}",
        WEEKDAYS[parts.weekday as usize % 7],
        MONTHS[parts.month as usize % 12],
        parts.day,
        parts.year
    )
}

fn format_time_string(parts: &Parts) -> String {
    format!(
        "{:02}:{:02}:{:02} GMT+0000 (UTC)",
        parts.hours, parts.minutes, parts.seconds
    )
}

fn format_iso(parts: &Parts) -> String {
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        parts.year,
        parts.month + 1,
        parts.day,
        parts.hours,
        parts.minutes,
        parts.seconds,
        parts.millis
    )
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(_) => value.text(),
        Value::Undefined => String::from("undefined"),
        Value::Null => String::from("null"),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(n) => format!("{n}"),
        _ => value.text(),
    }
}

fn invalid() -> Error {
    Error::new("RangeError", "Invalid time value")
}

pub(super) fn date_call<B: RuntimeBridge>(
    guest: &mut Guest<B>,
    name: &str,
    this: Value,
    args: Vec<Value>,
    construct: bool,
) -> Result<Option<Value>> {
    let arg = |index: usize| args.get(index).cloned().unwrap_or(Value::Undefined);
    match name {
        "Date" => {
            let time = if args.is_empty() {
                now_ms()
            } else if args.len() == 1 {
                let value = &args[0];
                if value.kind() == "Date" {
                    date_time(value).unwrap_or(f64::NAN)
                } else if matches!(value, Value::String(_)) {
                    parse_date(&value.text())
                } else {
                    clip_time(number(value))
                }
            } else {
                let Some(year) = finite_arg(&args, 0, 0.0) else {
                    return Ok(Some(if construct {
                        date_value(&guest.global, f64::NAN)
                    } else {
                        Value::string("Invalid Date")
                    }));
                };
                let Some(month) = finite_arg(&args, 1, 0.0) else {
                    return Ok(Some(if construct {
                        date_value(&guest.global, f64::NAN)
                    } else {
                        Value::string("Invalid Date")
                    }));
                };
                let Some(day) = finite_arg(&args, 2, 1.0) else {
                    return Ok(Some(if construct {
                        date_value(&guest.global, f64::NAN)
                    } else {
                        Value::string("Invalid Date")
                    }));
                };
                let Some(hours) = finite_arg(&args, 3, 0.0) else {
                    return Ok(Some(if construct {
                        date_value(&guest.global, f64::NAN)
                    } else {
                        Value::string("Invalid Date")
                    }));
                };
                let Some(minutes) = finite_arg(&args, 4, 0.0) else {
                    return Ok(Some(if construct {
                        date_value(&guest.global, f64::NAN)
                    } else {
                        Value::string("Invalid Date")
                    }));
                };
                let Some(seconds) = finite_arg(&args, 5, 0.0) else {
                    return Ok(Some(if construct {
                        date_value(&guest.global, f64::NAN)
                    } else {
                        Value::string("Invalid Date")
                    }));
                };
                let Some(millis) = finite_arg(&args, 6, 0.0) else {
                    return Ok(Some(if construct {
                        date_value(&guest.global, f64::NAN)
                    } else {
                        Value::string("Invalid Date")
                    }));
                };
                let mut year = year.trunc() as i64;
                if (0..=99).contains(&year) {
                    year += 1900;
                }
                time_from_parts(
                    year,
                    month.trunc() as i64,
                    day.trunc() as i64,
                    hours.trunc() as i64,
                    minutes.trunc() as i64,
                    seconds.trunc() as i64,
                    millis.trunc() as i64,
                )
            };
            if construct {
                return Ok(Some(date_value(&guest.global, time)));
            }
            let rendered = parts_from_time(time)
                .map(|parts| format_standard(&parts))
                .unwrap_or_else(|| String::from("Invalid Date"));
            Ok(Some(Value::string(&rendered)))
        }
        "Date.now" => Ok(Some(Value::Number(now_ms()))),
        "Date.parse" => Ok(Some(Value::Number(parse_date(&value_text(&arg(0)))))),
        "Date.UTC" => {
            if args.is_empty() || matches!(arg(0), Value::Undefined) {
                return Ok(Some(Value::Number(f64::NAN)));
            }
            let Some(year) = finite_arg(&args, 0, 0.0) else {
                return Ok(Some(Value::Number(f64::NAN)));
            };
            let Some(month) = finite_arg(&args, 1, 0.0) else {
                return Ok(Some(Value::Number(f64::NAN)));
            };
            let Some(day) = finite_arg(&args, 2, 1.0) else {
                return Ok(Some(Value::Number(f64::NAN)));
            };
            let Some(hours) = finite_arg(&args, 3, 0.0) else {
                return Ok(Some(Value::Number(f64::NAN)));
            };
            let Some(minutes) = finite_arg(&args, 4, 0.0) else {
                return Ok(Some(Value::Number(f64::NAN)));
            };
            let Some(seconds) = finite_arg(&args, 5, 0.0) else {
                return Ok(Some(Value::Number(f64::NAN)));
            };
            let Some(millis) = finite_arg(&args, 6, 0.0) else {
                return Ok(Some(Value::Number(f64::NAN)));
            };
            let mut year = year.trunc() as i64;
            if (0..=99).contains(&year) {
                year += 1900;
            }
            Ok(Some(Value::Number(time_from_parts(
                year,
                month.trunc() as i64,
                day.trunc() as i64,
                hours.trunc() as i64,
                minutes.trunc() as i64,
                seconds.trunc() as i64,
                millis.trunc() as i64,
            ))))
        }
        _ => {
            let Some(operation) = name
                .strip_prefix("Date.prototype.")
                .or_else(|| name.strip_prefix("Date."))
            else {
                return Ok(None);
            };
            if !METHODS.contains(&operation) {
                return Ok(None);
            }
            let time = date_time(&this)?;
            let result = match operation {
                "getTime" | "valueOf" => Value::Number(time),
                "getTimezoneOffset" => Value::Number(0.0),
                "toISOString" => match parts_from_time(time) {
                    Some(parts) => Value::string(&format_iso(&parts)),
                    None => return Err(invalid()),
                },
                "toJSON" => match parts_from_time(time) {
                    Some(parts) => Value::string(&format_iso(&parts)),
                    None => Value::Null,
                },
                "toUTCString" => match parts_from_time(time) {
                    Some(parts) => Value::string(&format_utc_string(&parts)),
                    None => Value::string("Invalid Date"),
                },
                "toString" => match parts_from_time(time) {
                    Some(parts) => Value::string(&format_standard(&parts)),
                    None => Value::string("Invalid Date"),
                },
                "toDateString" => match parts_from_time(time) {
                    Some(parts) => Value::string(&format_date_string(&parts)),
                    None => Value::string("Invalid Date"),
                },
                "toTimeString" => match parts_from_time(time) {
                    Some(parts) => Value::string(&format_time_string(&parts)),
                    None => Value::string("Invalid Date"),
                },
                "toLocaleString" => match parts_from_time(time) {
                    Some(parts) => Value::string(&format!(
                        "{}/{}/{}, {:02}:{:02}:{:02}",
                        parts.month + 1,
                        parts.day,
                        parts.year,
                        parts.hours,
                        parts.minutes,
                        parts.seconds
                    )),
                    None => Value::string("Invalid Date"),
                },
                "toLocaleDateString" => match parts_from_time(time) {
                    Some(parts) => Value::string(&format!(
                        "{}/{}/{}",
                        parts.month + 1,
                        parts.day,
                        parts.year
                    )),
                    None => Value::string("Invalid Date"),
                },
                "toLocaleTimeString" => match parts_from_time(time) {
                    Some(parts) => Value::string(&format!(
                        "{:02}:{:02}:{:02}",
                        parts.hours, parts.minutes, parts.seconds
                    )),
                    None => Value::string("Invalid Date"),
                },
                "getFullYear" | "getUTCFullYear" => {
                    Value::Number(parts_from_time(time).map_or(f64::NAN, |p| p.year as f64))
                }
                "getMonth" | "getUTCMonth" => {
                    Value::Number(parts_from_time(time).map_or(f64::NAN, |p| p.month as f64))
                }
                "getDate" | "getUTCDate" => {
                    Value::Number(parts_from_time(time).map_or(f64::NAN, |p| p.day as f64))
                }
                "getDay" | "getUTCDay" => {
                    Value::Number(parts_from_time(time).map_or(f64::NAN, |p| p.weekday as f64))
                }
                "getHours" | "getUTCHours" => {
                    Value::Number(parts_from_time(time).map_or(f64::NAN, |p| p.hours as f64))
                }
                "getMinutes" | "getUTCMinutes" => {
                    Value::Number(parts_from_time(time).map_or(f64::NAN, |p| p.minutes as f64))
                }
                "getSeconds" | "getUTCSeconds" => {
                    Value::Number(parts_from_time(time).map_or(f64::NAN, |p| p.seconds as f64))
                }
                "getMilliseconds" | "getUTCMilliseconds" => {
                    Value::Number(parts_from_time(time).map_or(f64::NAN, |p| p.millis as f64))
                }
                "setTime" => {
                    let next = clip_time(number(&arg(0)));
                    set_date_time(&this, next)?;
                    Value::Number(next)
                }
                "setMilliseconds" | "setUTCMilliseconds" => {
                    let Some(parts) = parts_from_time(time) else {
                        return Ok(Some(Value::Number(f64::NAN)));
                    };
                    let millis = int_arg(&args, 0, parts.millis);
                    let next = set_date_time(
                        &this,
                        time_from_parts(
                            parts.year,
                            parts.month,
                            parts.day,
                            parts.hours,
                            parts.minutes,
                            parts.seconds,
                            millis,
                        ),
                    )?;
                    Value::Number(next)
                }
                "setSeconds" | "setUTCSeconds" => {
                    let Some(parts) = parts_from_time(time) else {
                        return Ok(Some(Value::Number(f64::NAN)));
                    };
                    let seconds = int_arg(&args, 0, parts.seconds);
                    let millis = int_arg(&args, 1, parts.millis);
                    let next = set_date_time(
                        &this,
                        time_from_parts(
                            parts.year,
                            parts.month,
                            parts.day,
                            parts.hours,
                            parts.minutes,
                            seconds,
                            millis,
                        ),
                    )?;
                    Value::Number(next)
                }
                "setMinutes" | "setUTCMinutes" => {
                    let Some(parts) = parts_from_time(time) else {
                        return Ok(Some(Value::Number(f64::NAN)));
                    };
                    let minutes = int_arg(&args, 0, parts.minutes);
                    let seconds = int_arg(&args, 1, parts.seconds);
                    let millis = int_arg(&args, 2, parts.millis);
                    let next = set_date_time(
                        &this,
                        time_from_parts(
                            parts.year,
                            parts.month,
                            parts.day,
                            parts.hours,
                            minutes,
                            seconds,
                            millis,
                        ),
                    )?;
                    Value::Number(next)
                }
                "setHours" | "setUTCHours" => {
                    let Some(parts) = parts_from_time(time) else {
                        return Ok(Some(Value::Number(f64::NAN)));
                    };
                    let hours = int_arg(&args, 0, parts.hours);
                    let minutes = int_arg(&args, 1, parts.minutes);
                    let seconds = int_arg(&args, 2, parts.seconds);
                    let millis = int_arg(&args, 3, parts.millis);
                    let next = set_date_time(
                        &this,
                        time_from_parts(
                            parts.year,
                            parts.month,
                            parts.day,
                            hours,
                            minutes,
                            seconds,
                            millis,
                        ),
                    )?;
                    Value::Number(next)
                }
                "setDate" | "setUTCDate" => {
                    let Some(parts) = parts_from_time(time) else {
                        return Ok(Some(Value::Number(f64::NAN)));
                    };
                    let day = int_arg(&args, 0, parts.day);
                    let next = set_date_time(
                        &this,
                        time_from_parts(
                            parts.year,
                            parts.month,
                            day,
                            parts.hours,
                            parts.minutes,
                            parts.seconds,
                            parts.millis,
                        ),
                    )?;
                    Value::Number(next)
                }
                "setMonth" | "setUTCMonth" => {
                    let Some(parts) = parts_from_time(time) else {
                        return Ok(Some(Value::Number(f64::NAN)));
                    };
                    let month = int_arg(&args, 0, parts.month);
                    let day = int_arg(&args, 1, parts.day);
                    let next = set_date_time(
                        &this,
                        time_from_parts(
                            parts.year,
                            month,
                            day,
                            parts.hours,
                            parts.minutes,
                            parts.seconds,
                            parts.millis,
                        ),
                    )?;
                    Value::Number(next)
                }
                "setFullYear" | "setUTCFullYear" => {
                    let Some(parts) = parts_from_time(time) else {
                        return Ok(Some(Value::Number(f64::NAN)));
                    };
                    let year = int_arg(&args, 0, parts.year);
                    let month = int_arg(&args, 1, parts.month);
                    let day = int_arg(&args, 2, parts.day);
                    let next = set_date_time(
                        &this,
                        time_from_parts(
                            year,
                            month,
                            day,
                            parts.hours,
                            parts.minutes,
                            parts.seconds,
                            parts.millis,
                        ),
                    )?;
                    Value::Number(next)
                }
                _ => return Ok(None),
            };
            Ok(Some(result))
        }
    }
}
