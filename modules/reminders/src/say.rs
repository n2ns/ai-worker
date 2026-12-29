//! Times as he says them, always in Chinese, and as the window shows them.

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Weekday};
use nexus_language::tr;

/// A number below 1000, as people say it before a word for a unit.
pub fn number(number: u32) -> String {
    const DIGITS: [&str; 10] = ["零", "一", "二", "三", "四", "五", "六", "七", "八", "九"];
    let digit = |number: u32| DIGITS[number as usize % 10];
    match number {
        2 => "两".into(),
        0..=9 => digit(number).into(),
        10..=19 => format!("十{}", if number == 10 { "" } else { digit(number) }),
        20..=99 => {
            let ones = if number.is_multiple_of(10) {
                ""
            } else {
                digit(number)
            };
            format!("{}十{ones}", digit(number / 10))
        }
        _ => {
            let rest = match number % 100 {
                0 => String::new(),
                rest @ 1..=9 => format!("零{}", digit(rest)),
                rest @ 10..=19 => format!("一{}", self::number(rest)),
                rest => self::number(rest),
            };
            format!("{}百{rest}", digit(number / 100))
        }
    }
}

/// How long something takes, in milliseconds. Rounded, because he has already spent some of them.
pub fn duration(time: i64) -> String {
    let seconds = ((time.max(0) + 500) / 1000) as u32;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let mut text = String::new();
    for (count, unit) in [(hours, "个小时"), (minutes, "分钟"), (seconds, "秒")] {
        if count > 0 {
            text += &number(count);
            text += unit;
        }
    }
    text
}

pub fn time(time: NaiveTime) -> String {
    let (hour, minute) = (time.hour(), time.minute());
    let part = match hour {
        0..=4 => "凌晨",
        5..=8 => "早上",
        9..=11 => "上午",
        12 => "中午",
        13..=17 => "下午",
        _ => "晚上",
    };
    let hour = number(if hour > 12 { hour - 12 } else { hour });
    let minute = match minute {
        0 => String::new(),
        30 => "半".into(),
        2 => "零二分".into(),
        1..=9 => format!("零{}分", number(minute)),
        _ => format!("{}分", number(minute)),
    };
    format!("{part}{hour}点{minute}")
}

pub fn weekday(wd: Weekday) -> &'static str {
    match wd {
        Weekday::Mon => "周一",
        Weekday::Tue => "周二",
        Weekday::Wed => "周三",
        Weekday::Thu => "周四",
        Weekday::Fri => "周五",
        Weekday::Sat => "周六",
        Weekday::Sun => "周日",
    }
}

fn weekday_en(wd: Weekday) -> &'static str {
    match wd {
        Weekday::Mon => "Mon",
        Weekday::Tue => "Tue",
        Weekday::Wed => "Wed",
        Weekday::Thu => "Thu",
        Weekday::Fri => "Fri",
        Weekday::Sat => "Sat",
        Weekday::Sun => "Sun",
    }
}

const WEEKDAYS: [Weekday; 5] = [
    Weekday::Mon,
    Weekday::Tue,
    Weekday::Wed,
    Weekday::Thu,
    Weekday::Fri,
];
const WEEKENDS: [Weekday; 2] = [Weekday::Sat, Weekday::Sun];

/// Spoken recurrence prefix, such as "every workday" or "every Tuesday and Thursday".
pub fn weekly(days: &[Weekday]) -> String {
    if days == WEEKDAYS {
        return "每个工作日".into();
    }
    if days == WEEKENDS {
        return "每个周末".into();
    }
    match days {
        [] => "每周".into(),
        [only] => format!("每{}", weekday(*only)),
        [first, second] => format!("每{}和{}", weekday(*first), weekday(*second)),
        [head @ .., last] => {
            let head: Vec<_> = head.iter().map(|d| weekday(*d)).collect();
            format!("每{}和{}", head.join("、"), weekday(*last))
        }
    }
}

/// Window label for weekly reminders, in Chinese or English.
pub fn shown_weekly(days: &[Weekday], time: NaiveTime) -> String {
    let clock = time.format("%H:%M");
    if days == WEEKDAYS {
        return tr!("每个工作日 {clock}", "weekdays {clock}");
    }
    if days == WEEKENDS {
        return tr!("每个周末 {clock}", "weekends {clock}");
    }
    let zh: Vec<_> = days.iter().map(|d| weekday(*d)).collect();
    let en: Vec<_> = days.iter().map(|d| weekday_en(*d)).collect();
    let zh = zh.join("、");
    let en = en.join(", ");
    tr!("每{zh} {clock}", "every {en} {clock}")
}

fn year_spoken(year: i32) -> String {
    const DIGITS: [char; 10] = ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    year.to_string()
        .chars()
        .map(|c| c.to_digit(10).map_or(c, |d| DIGITS[d as usize]))
        .collect()
}

pub fn month_day(month: u32, day: u32) -> String {
    let part = |n: u32| {
        if n < 100 {
            self::number(n).replace('两', "二")
        } else {
            n.to_string()
        }
    };
    format!("{}月{}号", part(month), part(day))
}

pub fn day(date: NaiveDate, today: NaiveDate) -> String {
    let diff = (date - today).num_days();
    match diff {
        -2 => "前天".into(),
        -1 => "昨天".into(),
        0 => "今天".into(),
        1 => "明天".into(),
        2 => "后天".into(),
        _ => {
            let md = month_day(date.month(), date.day());
            let year = if date.year() == today.year() {
                String::new()
            } else if date.year() == today.year() + 1 {
                "明年".into()
            } else if date.year() == today.year() - 1 {
                "去年".into()
            } else {
                format!("{}年", year_spoken(date.year()))
            };
            if diff > 2 {
                format!("{year}{md}{}", weekday(date.weekday()))
            } else {
                format!("{year}{md}")
            }
        }
    }
}

pub fn at(time: NaiveDateTime, now: NaiveDateTime) -> String {
    format!(
        "{}{}",
        day(time.date(), now.date()),
        self::time(time.time())
    )
}

/// For the window.
pub fn shown(time: NaiveDateTime, now: NaiveDateTime) -> String {
    let clock = time.format("%H:%M");
    match (time.date() - now.date()).num_days() {
        -1 => tr!("昨天 {clock}", "yesterday {clock}"),
        0 => tr!("今天 {clock}", "today {clock}"),
        1 => tr!("明天 {clock}", "tomorrow {clock}"),
        _ => {
            let (year, month, day) = (time.year(), time.month(), time.day());
            let wd_zh = weekday(time.weekday());
            let wd_en = time.format("%a");
            let short = time.format("%b %-d");
            if year != now.year() {
                tr!(
                    "{year}年{month}月{day}日 {wd_zh} {clock}",
                    "{wd_en}, {short}, {year}, {clock}"
                )
            } else {
                tr!(
                    "{month}月{day}日 {wd_zh} {clock}",
                    "{wd_en}, {short}, {clock}"
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_numbers_and_times() {
        for (count, text) in [
            (2, "两"),
            (10, "十"),
            (12, "十二"),
            (20, "二十"),
            (45, "四十五"),
            (102, "一百零二"),
            (112, "一百一十二"),
            (168, "一百六十八"),
        ] {
            assert_eq!(number(count), text);
        }
        assert_eq!(duration(5_400_000), "一个小时三十分钟");
        assert_eq!(duration(599_996), "十分钟");
        for (hour, minute, text) in [
            (0, 0, "凌晨零点"),
            (8, 5, "早上八点零五分"),
            (12, 0, "中午十二点"),
            (14, 30, "下午两点半"),
            (20, 22, "晚上八点二十二分"),
        ] {
            let time = NaiveTime::from_hms_opt(hour, minute, 0).unwrap();
            assert_eq!(super::time(time), text);
        }
        let today = NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
        assert_eq!(
            day(NaiveDate::from_ymd_opt(2026, 12, 30).unwrap(), today),
            "十二月三十号周三"
        );
        assert_eq!(
            day(NaiveDate::from_ymd_opt(2027, 1, 4).unwrap(), today),
            "明年一月四号周一"
        );
        assert_eq!(
            day(NaiveDate::from_ymd_opt(2027, 3, 5).unwrap(), today),
            "明年三月五号周五"
        );
        assert_eq!(
            day(NaiveDate::from_ymd_opt(2028, 2, 29).unwrap(), today),
            "二零二八年二月二十九号周二"
        );
        assert_eq!(weekly(&WEEKDAYS), "每个工作日");
        assert_eq!(weekly(&WEEKENDS), "每个周末");
        assert_eq!(weekly(&[Weekday::Mon]), "每周一");
        assert_eq!(weekly(&[Weekday::Tue, Weekday::Thu]), "每周二和周四");
        assert_eq!(
            weekly(&[Weekday::Mon, Weekday::Wed, Weekday::Fri]),
            "每周一、周三和周五"
        );
    }
}
