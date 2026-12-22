use super::{Error, Result, Value, builtins::number};
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

const DAY: i128 = 86_400_000;
const LIMIT: i128 = DAY * 100_000_000;
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
type Parts = [i128; 7];
const BASE: Parts = [0, 0, 1, 0, 0, 0, 0];

struct Date(f64);

fn local_offset_ms(_t: i128) -> i128 {
    0
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or_else(
        |e| -(e.duration().as_millis() as f64),
        |d| d.as_millis() as f64,
    )
}

fn clip(t: f64) -> f64 {
    if t.abs() <= LIMIT as f64 {
        (t as i128) as f64
    } else {
        f64::NAN
    }
}

fn january(y: i128) -> i128 {
    let n = y - 1;
    n * 365 + n.div_euclid(4) - n.div_euclid(100) + n.div_euclid(400) - 719162
}

fn month_start(y: i128, m: i128) -> i128 {
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let starts = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    january(y) + starts[m as usize] + i128::from(leap && m >= 2)
}

fn make([y, m, d, h, min, s, ms]: Parts, local: bool, offset: i128) -> f64 {
    let days = month_start(y + m.div_euclid(12), m.rem_euclid(12)) + d - 1;
    let t = days * DAY + ((h * 60 + min) * 60 + s) * 1000 + ms - offset;
    let utc = if local { t - local_offset_ms(t) } else { t };
    if utc.abs() <= LIMIT {
        utc as f64
    } else {
        f64::NAN
    }
}

fn parts(t: i128) -> Parts {
    let day = t.div_euclid(DAY);
    let time = t.rem_euclid(DAY);
    let mut y = 1970 + (day * 400).div_euclid(146097);
    while january(y) > day {
        y -= 1;
    }
    while january(y + 1) <= day {
        y += 1;
    }
    let mut m = 0;
    while m < 11 && month_start(y, m + 1) <= day {
        m += 1;
    }
    [
        y,
        m,
        day - month_start(y, m) + 1,
        time / 3600000,
        time / 60000 % 60,
        time / 1000 % 60,
        time % 1000,
    ]
}

fn weekday(t: i128) -> usize {
    (t.div_euclid(DAY) + 4).rem_euclid(7) as usize
}

fn update(
    mut p: Parts,
    args: &[Value],
    start: usize,
    count: usize,
    short: bool,
    local: bool,
) -> f64 {
    if args.is_empty() {
        return f64::NAN;
    }
    for (field, arg) in p[start..start + count].iter_mut().zip(args) {
        let n = slot(arg).unwrap_or_else(|| number(arg));
        if !n.is_finite() || n.abs() > 1e25 {
            return f64::NAN;
        }
        *field = n as i128;
    }
    if short && (0..=99).contains(&p[0]) {
        p[0] += 1900;
    }
    make(p, local, 0)
}

fn digits(input: &mut &str, n: usize) -> Option<i128> {
    let field = input.get(..n)?;
    if !field.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    *input = &input[n..];
    field.parse().ok()
}

fn take(input: &mut &str, prefix: char) -> bool {
    if let Some(rest) = input.strip_prefix(prefix) {
        *input = rest;
        true
    } else {
        false
    }
}

fn clock(input: &mut &str) -> Option<i128> {
    let h = digits(input, 2)?;
    if !take(input, ':') {
        return None;
    }
    let m = digits(input, 2)?;
    (h <= 24 && m < 60).then_some(h * 60 + m)
}

fn iso(mut input: &str) -> Option<f64> {
    let mut p = BASE;
    p[0] = if take(&mut input, '-') {
        -digits(&mut input, 6).filter(|y| *y != 0)?
    } else if take(&mut input, '+') {
        digits(&mut input, 6)?
    } else {
        digits(&mut input, 4)?
    };
    if take(&mut input, '-') {
        p[1] = digits(&mut input, 2)? - 1;
        if take(&mut input, '-') {
            p[2] = digits(&mut input, 2)?;
        }
    }
    if !(0..12).contains(&p[1]) || !(1..=31).contains(&p[2]) {
        return None;
    }
    if input.is_empty() {
        return Some(make(p, false, 0));
    }
    if !take(&mut input, 'T') {
        return None;
    }
    p[4] = clock(&mut input)?;
    if take(&mut input, ':') {
        p[5] = digits(&mut input, 2)?;
        if take(&mut input, '.') {
            p[6] = digits(&mut input, 3)?;
        }
    }
    if p[5] >= 60 || p[4] * 60000 + p[5] * 1000 + p[6] > DAY {
        return None;
    }
    let local = input.is_empty();
    let mut offset = 0;
    if !local && !take(&mut input, 'Z') {
        let negative = take(&mut input, '-');
        if !negative && !take(&mut input, '+') {
            return None;
        }
        let minutes = clock(&mut input)?;
        if minutes >= 1440 {
            return None;
        }
        offset = minutes * if negative { -60000 } else { 60000 };
    }
    input.is_empty().then(|| make(p, local, offset))
}

fn display(t: f64, method: &str) -> String {
    if !t.is_finite() {
        return "Invalid Date".into();
    }
    let utc = matches!(method, "toISOString" | "toUTCString");
    let offset = if utc { 0 } else { local_offset_ms(t as i128) };
    let time = t as i128 + offset;
    let [y, m, d, h, min, s, ms] = parts(time);
    let clock = format!("{h:02}:{min:02}:{s:02}");
    if method == "toISOString" {
        let year = if (0..10000).contains(&y) {
            format!("{y:04}")
        } else {
            format!("{y:+07}")
        };
        return format!("{year}-{:02}-{d:02}T{clock}.{ms:03}Z", m + 1);
    }
    let day = DAYS[weekday(time)];
    let month = MONTHS[m as usize];
    let year = if y < 0 {
        format!("{y:05}")
    } else {
        format!("{y:04}")
    };
    if utc {
        return format!("{day}, {d:02} {month} {year} {clock} GMT");
    }
    if method.starts_with("toLocale") {
        let date = format!("{}/{d}/{y}", m + 1);
        let hour = (h + 11) % 12 + 1;
        let period = if h < 12 { "AM" } else { "PM" };
        let time = format!("{hour}:{min:02}:{s:02} {period}");
        return match method {
            "toLocaleDateString" => date,
            "toLocaleTimeString" => time,
            _ => format!("{date}, {time}"),
        };
    }
    let date = format!("{day} {month} {d:02} {year}");
    let sign = if offset < 0 { '-' } else { '+' };
    let zone = offset.abs() / 60000;
    let time = format!("{clock} GMT{sign}{:02}{:02}", zone / 60, zone % 60);
    match method {
        "toTimeString" => time,
        "toDateString" => date,
        _ => format!("{date} {time}"),
    }
}

fn rendered(input: &str) -> Option<f64> {
    let words: Vec<_> = input.split(' ').collect();
    let [_, a, b, year, time, zone] = words.as_slice() else {
        return None;
    };
    let utc = *zone == "GMT";
    let (month, date) = if utc { (b, a) } else { (a, b) };
    let mut p = BASE;
    p[0] = year.parse::<i32>().ok()?.into();
    p[1] = MONTHS.iter().position(|m| m == month)? as i128;
    p[2] = date.parse::<u8>().ok()?.into();
    let mut rest = *time;
    p[4] = clock(&mut rest)?;
    if !take(&mut rest, ':') {
        return None;
    }
    p[5] = digits(&mut rest, 2)?;
    let t = make(p, !utc, 0);
    let method = if utc { "toUTCString" } else { "toString" };
    (display(t, method) == input).then_some(t)
}

fn parse(input: &str) -> f64 {
    if input.len() > 64 {
        return f64::NAN;
    }
    iso(input).or_else(|| rendered(input)).unwrap_or(f64::NAN)
}

pub(super) fn string(value: &Value) -> String {
    display(slot(value).unwrap_or(f64::NAN), "toString")
}

pub(super) fn slot(value: &Value) -> Option<f64> {
    let object = value.as_object()?;
    let object = object.borrow();
    Some(object.payload.as_ref()?.downcast_ref::<Date>()?.0)
}

pub(super) fn json(t: f64) -> serde_json::Value {
    if t.is_finite() {
        serde_json::Value::String(display(t, "toISOString"))
    } else {
        serde_json::Value::Null
    }
}

const FIELDS: [&str; 8] = [
    "FullYear",
    "Month",
    "Date",
    "Hours",
    "Minutes",
    "Seconds",
    "Milliseconds",
    "Day",
];

pub(super) fn install(global: &Value) -> Value {
    let ctor = global.get("Date");
    let proto = Value::object("Object");
    proto.as_object().unwrap().borrow_mut().prototype = Some(global.get("Object").get("prototype"));
    ctor.put_hidden("prototype", proto.clone());
    proto.put_hidden("constructor", ctor);
    let symbol = Value::object("Symbol");
    symbol.as_object().unwrap().borrow_mut().payload =
        Some(Rc::new("Symbol.toPrimitive".to_owned()));
    global
        .get("Symbol")
        .put_hidden("toPrimitive", symbol.clone());
    let add = |name: &str| {
        proto.put_hidden(name, Value::native(format!("Date.prototype.{name}")));
    };
    for name in [
        "getTime",
        "setTime",
        "getTimezoneOffset",
        "valueOf",
        "toISOString",
        "toJSON",
        "toString",
        "toDateString",
        "toTimeString",
        "toUTCString",
        "toLocaleString",
        "toLocaleDateString",
        "toLocaleTimeString",
        "@@Symbol.toPrimitive",
    ] {
        add(name);
    }
    proto.put_hidden("toGMTString", proto.get("toUTCString"));
    for field in FIELDS {
        for prefix in ["", "UTC"] {
            add(&format!("get{prefix}{field}"));
            if field != "Day" {
                add(&format!("set{prefix}{field}"));
            }
        }
    }
    symbol
}

fn store(value: &Value, t: f64) -> Value {
    value.as_object().unwrap().borrow_mut().payload = Some(Rc::new(Date(t)));
    Value::Number(t)
}

pub(super) fn call(
    global: &Value,
    name: &str,
    this: &Value,
    args: &[Value],
    new: bool,
) -> Result<Value> {
    let first = args.first().unwrap_or(&Value::Undefined);
    if new && name != "Date" {
        return Err(Error::type_error("not a constructor"));
    }
    match name {
        "Date" if !new => return Ok(Value::string(display(now(), "toString"))),
        "Date" => {
            let t = match args {
                [] => now(),
                [Value::String(_)] => parse(&first.text()),
                [arg] => slot(arg).unwrap_or_else(|| clip(number(arg))),
                _ => update(BASE, args, 0, 7, true, true),
            };
            let value = Value::object("Date");
            value.as_object().unwrap().borrow_mut().prototype =
                Some(global.get("Date").get("prototype"));
            store(&value, t);
            return Ok(value);
        }
        "Date.now" => return Ok(Value::Number(now())),
        "Date.parse" => return Ok(Value::Number(parse(&first.text()))),
        "Date.UTC" => return Ok(Value::Number(update(BASE, args, 0, 7, true, false))),
        _ => {}
    }
    let t = slot(this).ok_or_else(|| Error::type_error("incompatible Date receiver"))?;
    let method = name.strip_prefix("Date.prototype.").unwrap_or("");
    match method {
        "valueOf" | "getTime" => return Ok(Value::Number(t)),
        "setTime" => {
            return Ok(store(
                this,
                clip(slot(first).unwrap_or_else(|| number(first))),
            ));
        }
        "getTimezoneOffset" => {
            return Ok(Value::Number(if t.is_finite() {
                (-local_offset_ms(t as i128)) as f64 / 60000.0
            } else {
                f64::NAN
            }));
        }
        "toJSON" if !t.is_finite() => return Ok(Value::Null),
        "toJSON" => return Ok(Value::string(display(t, "toISOString"))),
        "toISOString" if !t.is_finite() => {
            return Err(Error::new("RangeError", "Invalid time value"));
        }
        "@@Symbol.toPrimitive" => {
            return match first.text().as_str() {
                "number" => Ok(Value::Number(t)),
                "default" | "string" => Ok(Value::string(display(t, "toString"))),
                _ => Err(Error::type_error("invalid Date hint")),
            };
        }
        s if s.starts_with("to") => return Ok(Value::string(display(t, s))),
        _ => {}
    }
    let set = method.starts_with("set");
    let suffix = method.get(3..).unwrap_or("");
    let local = !suffix.starts_with("UTC");
    let field = suffix.strip_prefix("UTC").unwrap_or(suffix);
    let index = FIELDS
        .iter()
        .position(|&f| f == field)
        .ok_or_else(|| Error::type_error("unknown Date method"))?;
    if !t.is_finite() && !(set && index == 0) {
        return Ok(Value::Number(f64::NAN));
    }
    let time = t as i128;
    let time = if local && t.is_finite() {
        time + local_offset_ms(time)
    } else {
        time
    };
    let p = parts(time);
    if !set {
        let n = if index == 7 {
            weekday(time) as i128
        } else {
            p[index]
        };
        return Ok(Value::Number(n as f64));
    }
    let end = if index < 3 { 3 } else { 7 };
    Ok(store(
        this,
        update(p, args, index, end - index, false, local),
    ))
}
