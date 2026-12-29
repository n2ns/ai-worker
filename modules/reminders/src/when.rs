//! What the words about a time mean. The model only passes them on: what it computes itself can be wrong.

use crate::{
    holiday::{self, Holiday},
    say,
};
use chrono::{Datelike, Days, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Weekday};
use serde::{Deserialize, Serialize};

const SECOND: i64 = 1000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;
/// Whoever wants more than this says the day.
const LONGEST: i64 = 7 * 24 * HOUR;

pub const UNCLEAR: &str = "时间我没听明白，你再说一遍，要几点，或者多久以后？";
const MISHEARD: &str = "时间我没听准，你再说一遍，要几点，或者多久以后？";
const UNSUPPORTED: &str = "我现在只会定多久以后、具体哪天几点（比如明天、下周一、3月5号、中秋节），还有每天、每个工作日或每周几几点，这种说法还不会。你换个说法？";
const TOO_LONG: &str = "这也太久了，最多定七天以后。";
/// Phrases like "ten minutes early" and "before eight" leave the exact time unclear.
pub const EXACTLY: &str = "直接说几点，或者多久以后：具体什么时候提醒？";
const WHICH_DAY: &str = "你说的是哪一天？";
const WHAT_TIME: &str = "具体几点提醒你？";
const ONCE_OR_DAILY: &str = "是每天都提醒，还是就提醒这一次？";
const ONCE_OR_WEEKLY: &str = "是按周重复提醒，还是就提醒这一次？";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum When {
    /// At this time since 1970, in milliseconds, whatever the clock on the wall shows then.
    After(i64),
    /// When the clock on the wall shows this.
    At(NaiveDateTime),
    Daily {
        time: NaiveTime,
        /// 1970 while nobody has looked for it.
        #[serde(default, skip_serializing_if = "is_unknown")]
        next: NaiveDateTime,
    },
    Weekly {
        /// Sorted, deduplicated, non-empty list of weekdays (Mon..Sun).
        days: Vec<Weekday>,
        time: NaiveTime,
        /// 1970 while nobody has looked for it.
        #[serde(default, skip_serializing_if = "is_unknown")]
        next: NaiveDateTime,
    },
}

fn is_unknown(next: &NaiveDateTime) -> bool {
    *next == NaiveDateTime::default()
}

impl When {
    /// The next time, if it repeats.
    pub(crate) fn next(&self) -> Option<NaiveDateTime> {
        match self {
            Self::Daily { next, .. } | Self::Weekly { next, .. } => Some(*next),
            Self::After(_) | Self::At(_) => None,
        }
    }

    pub(crate) fn without_next(&self) -> Self {
        let mut when = self.clone();
        if let Self::Daily { next, .. } | Self::Weekly { next, .. } = &mut when {
            *next = NaiveDateTime::default();
        }
        when
    }
}

/// Put the days in order, or fail if there are none.
pub fn check_days(when: &mut When) -> Result<(), &'static str> {
    if let When::Weekly { days, .. } = when {
        let mask = days_mask(days);
        if mask == 0 {
            return Err("a weekly reminder has no days");
        }
        *days = mask_to_days(mask);
    }
    Ok(())
}

const ALL_DAYS: [Weekday; 7] = [
    Weekday::Mon,
    Weekday::Tue,
    Weekday::Wed,
    Weekday::Thu,
    Weekday::Fri,
    Weekday::Sat,
    Weekday::Sun,
];
const WEEKDAYS_MASK: u8 = 0b001_1111;
const WEEKENDS_MASK: u8 = 0b110_0000;
const ALL_DAYS_MASK: u8 = 0b111_1111;

fn day_bit(wd: Weekday) -> u8 {
    1 << wd.num_days_from_monday()
}

pub fn days_mask(days: &[Weekday]) -> u8 {
    days.iter().fold(0, |mask, &wd| mask | day_bit(wd))
}

pub fn mask_to_days(mask: u8) -> Vec<Weekday> {
    ALL_DAYS
        .into_iter()
        .filter(|&wd| mask & day_bit(wd) != 0)
        .collect()
}

fn add_range(mask: &mut u8, start: Weekday, end: Weekday) {
    let mut cur = start.num_days_from_monday();
    let target = end.num_days_from_monday();
    loop {
        *mask |= 1 << cur;
        if cur == target {
            break;
        }
        cur = (cur + 1) % 7;
    }
}

/// Shift every day in a 7-bit weekday mask forward by one day (Mon -> Tue, ..., Sun -> Mon).
fn shift_mask(mask: u8) -> u8 {
    ((mask << 1) | (mask >> 6)) & ALL_DAYS_MASK
}

/// A part of the day, as people name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Dawn,
    Morning,
    Noon,
    Afternoon,
    Evening,
    Night,
}
use Part::*;

/// The longer ones first, because they can begin with a shorter one.
const PARTS: [(&str, Part); 20] = [
    ("凌晨", Dawn),
    ("清晨", Morning),
    ("清早", Morning),
    ("一大早", Morning),
    ("一早上", Morning),
    ("一早", Morning),
    ("大早上", Morning),
    ("早晨", Morning),
    ("早上", Morning),
    ("上午", Morning),
    ("中午", Noon),
    ("正午", Noon),
    ("下午", Afternoon),
    ("傍晚", Evening),
    ("晚上", Evening),
    ("夜晚", Evening),
    ("夜里", Night),
    ("深夜", Night),
    ("半夜", Night),
    ("午夜", Night),
];
/// Only in what the user types.
const PARTS_IN_ENGLISH: [(&str, Part); 6] = [
    ("afternoon", Afternoon),
    ("morning", Morning),
    ("noon", Noon),
    ("evening", Evening),
    ("night", Evening),
    ("tonight", Evening),
];

const DAYS: [(&str, u64); 9] = [
    ("大后天", 3),
    ("今天", 0),
    ("今日", 0),
    ("今儿", 0),
    ("明天", 1),
    ("明日", 1),
    ("明儿", 1),
    ("后天", 2),
    ("后日", 2),
];

/// These look like something about the time, but say nothing about it.
const NOTHING: [&str; 24] = [
    "早上好",
    "上午好",
    "中午好",
    "下午好",
    "晚上好",
    "早安",
    "晚安",
    "以后",
    "之后",
    "目前",
    "早点",
    "晚点",
    "一点儿",
    "前往",
    "前台",
    "前面",
    "前端",
    "前门",
    "前妻",
    "前女友",
    "前男友",
    "面前",
    "跟前",
    "从前",
];

/// The hour that is meant, and whether it belongs to the next day already.
fn hour_in(part: Part, hour: u32) -> Option<(u32, bool)> {
    Some(match (part, hour) {
        (Dawn, 0..=6) => (hour, false),
        (Dawn, 12) => (0, false),
        (Morning, 1..=12) => (hour, false),
        (Noon, 11..=14) => (hour, false),
        (Noon, 1..=2) => (hour + 12, false),
        (Afternoon, 12..=23) => (hour, false),
        (Afternoon, 1..=11) => (hour + 12, false),
        (Evening, 5..=11) | (Night, 7..=11) => (hour + 12, false),
        (Evening | Night, 17..=23) => (hour, false),
        (Evening | Night, 0 | 12 | 24) => (0, true),
        (Evening, 1..=4) | (Night, 1..=6) => (hour, true),
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WeekScope {
    /// A weekday explicitly tied to this week.
    This,
    /// A weekday explicitly tied to next week.
    Next,
    /// A weekday with no week specified.
    Plain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Year {
    This,
    Next,
    /// The next one that has not passed.
    Plain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Which {
    Every,
    /// Non-empty 7-bit bitmask of weekdays (bit 0 = Mon .. bit 6 = Sun).
    Weekly(u8),
    /// So many days from now.
    Day(u64),
    Weekday(WeekScope, Weekday),
    /// Calendar month and day (1-based, validated during resolution so invalid dates get a clear question).
    MonthDay(u32, u32),
    Holiday(Year, Holiday),
    /// Day of month without month (1-based, validated during resolution).
    DayOfMonth(u32),
}

impl Which {
    fn is_one_shot(self) -> bool {
        !matches!(self, Self::Every | Self::Weekly(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Clock {
    which: Option<Which>,
    /// Check a second date in the same phrase, such as "tomorrow, Monday", for consistency.
    also: Option<Which>,
    part: Option<Part>,
    hour: u32,
    minute: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Parsed {
    After(i64),
    /// So much later than it was before, or sooner.
    Shift(i64),
    Clock(Clock),
}

/// A piece of what somebody says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Token {
    Which(Which),
    Part(Part),
    Time(u32, u32),
    Wait(i64),
    Shift(i64),
    /// Another expression for a day, such as "Monday" or "in three days".
    Date,
    /// A week expression that can take a weekday, such as "the week after next".
    Week,
    /// A modifier that affects an adjacent time, as in "ten to eight".
    Odd,
    /// A modifier like "before" can refer to a time several words away.
    Before,
    /// A linking particle inside a time expression.
    Glue,
    Other,
}

/// What a text says, without spaces. Marks between two numbers stay, because 3-5 is not 35.
struct Words(Vec<char>, usize);

const NUMERALS: &str = "零〇一二两俩三四五六七八九十百";

fn is_numeral(c: char) -> bool {
    c.is_ascii_digit() || NUMERALS.contains(c)
}

impl Words {
    /// With `marks`, the other marks stay as `|`.
    fn new(text: &str, marks: bool) -> Self {
        let plain = |c: char| match c {
            '：' => ':',
            '０'..='９' => char::from_digit(c as u32 - '０' as u32, 10).unwrap_or(c),
            c => c.to_ascii_lowercase(),
        };
        let text: Vec<char> = text.chars().map(plain).collect();
        let mut words = Vec::new();
        for (at, c) in text.iter().copied().enumerate() {
            let between = words.last().copied().is_some_and(is_numeral)
                && text.get(at + 1).copied().is_some_and(is_numeral);
            match c {
                ':' => words.push(c),
                _ if c.is_alphanumeric() => words.push(c),
                '，' | '。' | '；' | '！' | '？' | '\n' if marks => words.push('|'),
                '.' | '．' if between => words.push('.'),
                _ if between => words.push('-'),
                _ if marks && !c.is_whitespace() => words.push('|'),
                _ => {}
            }
        }
        Self(words, 0)
    }

    fn done(&self) -> bool {
        self.1 == self.0.len()
    }

    fn peek(&self) -> Option<char> {
        self.0.get(self.1).copied()
    }

    fn take(&mut self, word: &str) -> bool {
        let count = word.chars().count();
        let rest = self.0[self.1..].iter().take(count).copied();
        let found = rest.eq(word.chars());
        if found {
            self.1 += count;
        }
        found
    }

    fn any(&mut self, words: &[&str]) -> bool {
        words.iter().any(|word| self.take(word))
    }

    fn one<T: Copy>(&mut self, words: &[(&str, T)]) -> Option<T> {
        words
            .iter()
            .find_map(|(word, meaning)| self.take(word).then_some(*meaning))
    }

    /// Go back unless `read` finds something.
    fn attempt<T>(&mut self, read: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        let begin = self.1;
        let found = read(self);
        if found.is_none() {
            self.1 = begin;
        }
        found
    }

    /// Parse a number below 100,000. Return `None` for a vague quantity like "five or six".
    fn number(&mut self) -> Option<u32> {
        self.attempt(|words| {
            let rest = &words.0[words.1..];
            let digits = rest.iter().take_while(|c| c.is_ascii_digit()).count();
            if digits > 0 {
                let number: String = rest[..digits].iter().collect();
                words.1 += digits;
                return (digits <= 5).then(|| number.parse().ok()).flatten();
            }
            let (mut total, mut last, mut count) = (0, None, 0);
            // In spoken Chinese, a digit after "one hundred" denotes tens unless a zero intervenes.
            let mut open = false;
            for c in rest {
                let digit = "零一二三四五六七八九".chars().position(|known| known == *c);
                let digit = match c {
                    '两' | '俩' => Some(2),
                    '〇' => Some(0),
                    _ => digit,
                };
                match (digit, c) {
                    (Some(0), _) if last.is_none() => open = false,
                    (Some(digit), _) if last.is_none() => last = Some(digit as u32),
                    (Some(_), _) => return None,
                    (None, '十') => {
                        total += last.take().unwrap_or(1) * 10;
                        open = false;
                    }
                    (None, '百') => {
                        total += last.take()? * 100;
                        open = true;
                    }
                    _ => break,
                }
                count += 1;
            }
            words.1 += count;
            (count > 0 && !(open && last.is_some())).then(|| total + last.unwrap_or(0))
        })
    }

    /// A duration, such as "an hour and a half", "1.5 hours" or "five minutes".
    fn duration(&mut self) -> Option<i64> {
        self.attempt(|words| {
            let hours = words.attempt(|words| {
                if words.any(&["半个小时", "半小时", "半个钟头", "半个钟"]) {
                    return Some(HOUR / 2);
                }
                let count = i64::from(words.number()?);
                let half = words.any(&[".5", "点五"]);
                words.take("个");
                let half = half || words.take("半");
                let unit = words.any(&["小时", "钟头", "钟"]);
                let half = half || unit && words.take("半");
                unit.then_some(count * HOUR + if half { HOUR / 2 } else { 0 })
            });
            if hours.is_some() {
                words.any(&["零", "又"]);
            }
            let minutes = words.attempt(|words| {
                if words.take("半分钟") {
                    return Some(MINUTE / 2);
                }
                let count = i64::from(words.number()?);
                if words.take("刻钟") {
                    return Some(count * 15 * MINUTE);
                }
                // In Chinese, 3:05 and a duration of 3.5 minutes share a spoken prefix.
                let early = words.take(".5")
                    || words
                        .attempt(|words| {
                            let begin = words.any(&["点五分钟"]);
                            begin.then(|| words.1 -= 2)
                        })
                        .is_some();
                let late = !early && words.take("分半");
                if late {
                    words.take("钟");
                }
                let unit = late || words.any(&["分钟", "分"]);
                let half = if early || late { MINUTE / 2 } else { 0 };
                unit.then_some(count * MINUTE + half)
            });
            let seconds = words.attempt(|words| {
                let count = i64::from(words.number()?);
                words.any(&["秒钟", "秒"]).then_some(count * SECOND)
            });
            let parts = [hours, minutes, seconds];
            let some = parts.iter().any(Option::is_some);
            some.then(|| parts.into_iter().flatten().sum())
        })
    }

    /// A time of day, such as "half past eight" or "20:00".
    fn time(&mut self) -> Option<(u32, u32)> {
        self.attempt(|words| {
            let hour = words.number()?;
            let minute = if words.take(":") {
                words.number()?
            } else if words.any(&["点钟", "点整"]) {
                0
            } else if words.any(&["点", "时"]) {
                if words.take("半") {
                    30
                } else if words.take("一刻") {
                    15
                } else if words.take("三刻") {
                    45
                } else {
                    words.attempt(Self::minute).unwrap_or(0)
                }
            } else {
                return None;
            };
            (hour <= 24 && minute < 60).then_some((hour, minute))
        })
    }

    /// Exclude digits that start the next word or count people and objects after the hour.
    fn minute(&mut self) -> Option<u32> {
        let zero = matches!(self.peek(), Some('零' | '〇' | '0'));
        let minute = self.number()?;
        let counts = |c| "个位人名号天条份件块元月日".contains(c);
        let alone = (zero || minute >= 10) && !self.peek().is_some_and(counts);
        (self.take("分") || alone).then_some(minute)
    }

    fn part(&mut self) -> Option<Part> {
        self.one(&PARTS)
    }

    /// Allow a second Chinese week marker before the weekday in "Wednesday of next week".
    fn again(&mut self, week: &[&str]) {
        self.attempt(|words| {
            words.take("的");
            words.any(week).then_some(())
        });
    }

    /// A one-time weekday reference, such as "this Monday", "next Wednesday" or "Friday".
    fn weekday(&mut self) -> Option<Which> {
        const WEEK: [&str; 3] = ["星期", "礼拜", "周"];
        const DAY: [(&str, Weekday); 15] = [
            ("一", Weekday::Mon),
            ("二", Weekday::Tue),
            ("三", Weekday::Wed),
            ("四", Weekday::Thu),
            ("五", Weekday::Fri),
            ("六", Weekday::Sat),
            ("日", Weekday::Sun),
            ("天", Weekday::Sun),
            ("1", Weekday::Mon),
            ("2", Weekday::Tue),
            ("3", Weekday::Wed),
            ("4", Weekday::Thu),
            ("5", Weekday::Fri),
            ("6", Weekday::Sat),
            ("7", Weekday::Sun),
        ];
        self.attempt(|words| {
            let scope = if words.any(&["下个", "下"]) {
                WeekScope::Next
            } else if words.any(&["这个", "这", "本"]) {
                WeekScope::This
            } else {
                WeekScope::Plain
            };
            words.any(&WEEK).then_some(())?;
            if !matches!(scope, WeekScope::Plain) {
                words.again(&WEEK);
            }
            let day = words.one(&DAY)?;
            Some(Which::Weekday(scope, day))
        })
    }

    /// A calendar date, such as March 5 or December 25.
    fn month_day(&mut self) -> Option<Which> {
        self.attempt(|words| {
            let month = words.number()?;
            words.any(&["月份", "月"]).then_some(())?;
            let day = words.number()?;
            words.any(&["号", "日"]).then_some(())?;
            Some(Which::MonthDay(month, day))
        })
    }

    /// A holiday, such as "next year's Mid-Autumn Festival" or "New Year's Day".
    fn holiday(&mut self, last: Option<Token>) -> Option<Which> {
        self.attempt(|words| {
            let year = words.one(&[("今年", Year::This), ("明年", Year::Next)]);
            words.take("的");
            let known = words.holiday_name(year.is_none().then_some(last).flatten())?;
            // Allow the numeric holiday name followed by its full name, as in "May 1, Labor Day".
            words.attempt(|words| (words.holiday_name(None)? == known).then_some(()));
            words.any(&["当天", "当日", "那天", "那一天", "这天", "这一天"]);
            Some(Which::Holiday(year.unwrap_or(Year::Plain), known))
        })
    }

    fn holiday_name(&mut self, last: Option<Token>) -> Option<Holiday> {
        if let Some(known) = self.one(&holiday::NAMES) {
            return Some(known);
        }
        // Exclude clock times, the Double Eleven shopping festival and parts of longer numbers.
        let before = self.1.checked_sub(1).map(|at| self.0[at]);
        if before.is_some_and(|c| is_numeral(c) || "双第初.-:".contains(c))
            || matches!(last, Some(Token::Part(_) | Token::Time(..)))
        {
            return None;
        }
        const AFTER: [&str; 12] = [
            "当天",
            "当日",
            "那天",
            "那一天",
            "这天",
            "这一天",
            "的",
            "早",
            "晚",
            "提醒",
            "叫",
            "|",
        ];
        self.attempt(|words| {
            let known = words.one(&holiday::NUMBERS)?;
            let begin = words.1;
            let ends = words.done()
                || words.any(&AFTER)
                || words.part().is_some()
                || words.one(&holiday::NAMES).is_some()
                // The numerals can also mean "around eleven or twelve".
                || (known != Holiday::National && words.time().is_some());
            words.1 = begin;
            ends.then_some(known)
        })
    }

    /// A day without a month, such as "the fifth". Exclude labels like "meeting room 3".
    fn day_of_month(&mut self) -> Option<Which> {
        const NOT_DATE: [&str; 32] = [
            "会议室",
            "单元",
            "楼",
            "室",
            "线",
            "口",
            "门",
            "桌",
            "座",
            "床",
            "窗",
            "厅",
            "馆",
            "路",
            "街",
            "院",
            "栋",
            "幢",
            "排",
            "列",
            "组",
            "队",
            "班",
            "车",
            "房",
            "位",
            "台",
            "机",
            "码",
            "任务",
            "闹钟",
            "号",
        ];
        const REMINDER_OBJ: [&str; 12] = [
            "提醒改",
            "提醒删",
            "提醒取",
            "提醒推",
            "提醒提",
            "提醒调",
            "提醒换",
            "提醒挪",
            "提醒延",
            "提醒的",
            "提醒关",
            "提醒停",
        ];
        self.attempt(|words| {
            let day = words.number()?;
            words.any(&["号", "日"]).then_some(())?;
            let starts = |word: &str| {
                let count = word.chars().count();
                words.0[words.1..]
                    .iter()
                    .take(count)
                    .copied()
                    .eq(word.chars())
            };
            let next_is_object =
                NOT_DATE.iter().any(|w| starts(w)) || REMINDER_OBJ.iter().any(|w| starts(w));
            (!next_is_object).then_some(Which::DayOfMonth(day))
        })
    }

    /// Weekly recurrences can name workdays, weekends, a single weekday,
    /// a list of weekdays or a range such as Monday through Friday.
    fn weekly(&mut self) -> Option<Which> {
        const WEEK: [&str; 3] = ["星期", "礼拜", "周"];
        const DAY: [(&str, Weekday); 15] = [
            ("一", Weekday::Mon),
            ("二", Weekday::Tue),
            ("三", Weekday::Wed),
            ("四", Weekday::Thu),
            ("五", Weekday::Fri),
            ("六", Weekday::Sat),
            ("日", Weekday::Sun),
            ("天", Weekday::Sun),
            ("1", Weekday::Mon),
            ("2", Weekday::Tue),
            ("3", Weekday::Wed),
            ("4", Weekday::Thu),
            ("5", Weekday::Fri),
            ("6", Weekday::Sat),
            ("7", Weekday::Sun),
        ];
        // Workdays imply repetition. Weekends need an explicit recurrence marker.
        if let Some(which) = self.attempt(|words| {
            let every = words.any(&["每逢", "每个", "每", "逢"]);
            if words.take("工作日") {
                return Some(Which::Weekly(WEEKDAYS_MASK));
            }
            if every && words.take("周末") {
                return Some(Which::Weekly(WEEKENDS_MASK));
            }
            None
        }) {
            return Some(which);
        }

        // Accept weekday lists and ranges, including a range without "every".
        self.attempt(|words| {
            let every = words.any(&["每逢", "每个", "每", "逢"]);
            words.any(&WEEK).then_some(())?;
            let first = words.one(&DAY)?;
            let mut mask = 0u8;
            let first_range = words.attempt(|words| {
                words.any(&["到", "至"]).then_some(())?;
                words.any(&["每逢", "每个", "每", "逢"]);
                words.any(&WEEK);
                words.one(&DAY)
            });
            match first_range {
                Some(end) => add_range(&mut mask, first, end),
                None if !every => return None,
                None => mask |= day_bit(first),
            }
            loop {
                let added = words.attempt(|words| {
                    let _sep = words.any(&["和", "跟", "还有", "与", "|"]);
                    let has_week = words
                        .attempt(|words| {
                            words.any(&["每逢", "每个", "每", "逢"]);
                            words.any(&WEEK).then_some(())
                        })
                        .is_some();
                    if !has_week {
                        let begin = words.1;
                        let is_other = words.time().is_some()
                            || words.duration().is_some()
                            // The Chinese phrase for "early every Friday" ends in a time of day.
                            || words.part().is_some()
                            || words.month_day().is_some()
                            || words.day_of_month().is_some();
                        words.1 = begin;
                        if is_other {
                            return None;
                        }
                    }
                    let day = words.one(&DAY)?;
                    if !has_week {
                        let counts = |c: char| {
                            c.is_ascii_digit()
                                || "十百个位人名号天条份件块元月日点时分秒:".contains(c)
                        };
                        if words.peek().is_some_and(counts) {
                            return None;
                        }
                    }
                    let range_end = words.attempt(|words| {
                        words.any(&["到", "至"]).then_some(())?;
                        words.any(&["每逢", "每个", "每", "逢"]);
                        words.any(&WEEK);
                        words.one(&DAY)
                    });
                    Some((day, range_end))
                });
                let Some((day, range_end)) = added else {
                    break;
                };
                match range_end {
                    Some(end) => add_range(&mut mask, day, end),
                    None => mask |= day_bit(day),
                }
            }
            Some(if mask == ALL_DAYS_MASK {
                Which::Every
            } else {
                Which::Weekly(mask)
            })
        })
    }

    /// Unsupported dates include last Monday, nonworking days and a month without a day.
    fn unsupported_date(&mut self) -> Option<Token> {
        const WEEK: [&str; 3] = ["星期", "礼拜", "周"];
        const DAY: [&str; 15] = [
            "一", "二", "三", "四", "五", "六", "日", "天", "末", "1", "2", "3", "4", "5", "6",
        ];
        if self.any(&["非工作日", "周末", "隔天", "昨天", "昨晚", "前天"]) {
            return Some(Token::Date);
        }
        let week = self.attempt(|words| {
            if words.any(&["下下", "上个", "上"]) && words.any(&WEEK) {
                let _ = words.any(&DAY);
                return Some(());
            }
            // Without a weekday, "this week" and "next week" are ambiguous.
            // A weekday can repeat the week marker in Chinese.
            if words.any(&["下个", "下", "这个", "这", "本"]) && words.any(&WEEK) {
                let begin = words.1;
                words.again(&WEEK);
                let has_day = words.any(&DAY) || words.take("7");
                words.1 = begin;
                if !has_day {
                    return Some(());
                }
            }
            None
        });
        let count = |words: &mut Self| {
            words.number()?;
            if words.any(&["月份", "月"]) {
                // Reject only a month with no day.
                let begin = words.1;
                let has_day = words.number().is_some() && words.any(&["号", "日"]);
                words.1 = begin;
                if !has_day {
                    return Some(());
                }
                return None;
            }
            words.take("个");
            let unit = words.any(&["天", "周", "星期", "礼拜", "月", "年"]);
            (unit && words.any(&["后", "以后", "之后", "过后"])).then_some(())
        };
        let week = week.or_else(|| self.attempt(count));
        week.map(|()| Token::Week)
    }

    fn shift(&mut self) -> Option<i64> {
        const SHIFTS: [(&str, i64); 25] = [
            ("往后推迟", 1),
            ("往后推", 1),
            ("往后挪", 1),
            ("往后延", 1),
            ("往后", 1),
            ("向后推", 1),
            ("推迟", 1),
            ("推后", 1),
            ("推", 1),
            ("顺延", 1),
            ("延后", 1),
            ("延迟", 1),
            ("延期", 1),
            ("延长", 1),
            ("延", 1),
            ("后延", 1),
            ("挪后", 1),
            ("晚", 1),
            ("往前推", -1),
            ("往前挪", -1),
            ("往前提", -1),
            ("往前", -1),
            ("提前", -1),
            ("提早", -1),
            ("早", -1),
        ];
        self.attempt(|words| {
            words.take("再");
            let sign = words.one(&SHIFTS)?;
            words.any(&["了", "上"]);
            // A classifier can precede "half an hour" in a snooze request.
            words.take("个");
            Some(sign * words.duration()?)
        })
    }

    fn token(&mut self, last: Option<Token>) -> Token {
        if self.any(&NOTHING) {
            return Token::Other;
        }
        if let Some(which) = self.holiday(last) {
            return Token::Which(which);
        }
        if let Some(date) = self.unsupported_date() {
            return date;
        }
        if let Some(time) = self.shift() {
            return Token::Shift(time);
        }
        if self.any(&["最晚", "最早", "最迟", "不晚于", "不早于"]) {
            return Token::Odd;
        }
        if self.any(&["提前", "提早"]) {
            return Token::Before;
        }
        // Detect lists of relative dates, weekdays, calendar dates or times of day.
        let list = self.attempt(|words| {
            words.any(&["和", "跟", "还有", "与", "|"]).then_some(())?;
            let begin = words.1;
            let more = match last? {
                Token::Which(_) => {
                    words.one(&DAYS).is_some()
                        || words.holiday(None).is_some()
                        || words.weekday().is_some()
                        || words.month_day().is_some()
                        || words.day_of_month().is_some()
                }
                Token::Part(_) => words.part().is_some(),
                _ => false,
            };
            words.1 = begin;
            more.then_some(Token::Glue)
        });
        if let Some(list) = list {
            return list;
        }
        if self.any(&["每天", "每日", "天天"]) {
            return Token::Which(Which::Every);
        }
        if let Some(which) = self.weekly() {
            return Token::Which(which);
        }
        if self.take("每") {
            self.take("个");
            let part = |words: &mut Self| {
                words
                    .part()
                    .map(|_| ())
                    .or_else(|| words.any(&["早", "晚"]).then_some(()))
            };
            let begin = self.1;
            let daily = part(self).is_some();
            self.1 = begin;
            return if daily {
                Token::Which(Which::Every)
            } else {
                Token::Odd
            };
        }
        if self.take("差") {
            let _ = self.duration().is_some() || self.any(&["一刻"]);
            return Token::Odd;
        }
        if let Some(time) = self.duration() {
            return Token::Wait(time);
        }
        if let Some((hour, minute)) = self.time() {
            return Token::Time(hour, minute);
        }
        if let Some(which) = self.weekday() {
            return Token::Which(which);
        }
        if let Some(which) = self.month_day() {
            return Token::Which(which);
        }
        if let Some(which) = self.day_of_month() {
            return Token::Which(which);
        }
        if let Some(day) = self.one(&DAYS) {
            return Token::Which(Which::Day(day));
        }
        for (word, day) in [("今", 0), ("明", 1)] {
            if self.take(word) {
                let begin = self.1;
                let part = self.part().is_some() || self.any(&["早", "晚"]);
                self.1 = begin;
                let day = Token::Which(Which::Day(day));
                return if part { day } else { Token::Other };
            }
        }
        if let Some(part) = self.part() {
            return Token::Part(part);
        }
        // "New Year's Eve" can already include the evening marker. Avoid counting it twice.
        if matches!(last, Some(Token::Which(Which::Holiday(..)))) && self.take("夜") {
            let begin = self.1;
            let again = self.part().is_some();
            self.1 = begin;
            return if again {
                Token::Glue
            } else {
                Token::Part(Evening)
            };
        }
        for (word, part) in [("早", Morning), ("晚", Evening)] {
            if self.take(word) {
                let near =
                    matches!(last, Some(Token::Which(_))) || self.peek().is_some_and(is_numeral);
                return if near {
                    Token::Part(part)
                } else {
                    Token::Other
                };
            }
        }
        if self.any(&["之前", "以前", "前"]) {
            return Token::Before;
        }
        if self.any(&["隔", ".", "-"]) {
            return Token::Odd;
        }
        if self.any(&["的", "在", "都"]) {
            return Token::Glue;
        }
        self.1 += 1;
        Token::Other
    }

    fn tokens(mut self) -> Vec<Token> {
        let mut tokens = Vec::new();
        while !self.done() {
            let token = self.token(tokens.last().copied());
            tokens.push(token);
        }
        tokens
    }

    fn after(&mut self) -> Option<i64> {
        self.any(&["从现在开始", "从现在起", "现在"]);
        self.any(&["再过", "再等", "过", "等", "再"]);
        let duration = self.duration()?;
        self.any(&["以后", "之后", "过后", "后"]);
        self.done().then_some(duration)
    }
}

/// Parse a delay such as "ten minutes" only if it accounts for the entire input.
pub fn duration(text: &str) -> Option<i64> {
    let time = Words::new(text, false).after();
    time.filter(|time| (SECOND..=LONGEST).contains(time))
}

/// The text without marks, except between two numbers.
pub fn bare(text: &str) -> String {
    Words::new(text, false).0.into_iter().collect()
}

/// A weekday without an explicit week, such as "Wednesday" on its own.
fn plain(day: Option<Which>) -> bool {
    matches!(day, Some(Which::Weekday(WeekScope::Plain, _)))
}

fn parse(text: &str) -> Result<Parsed, String> {
    if let Some(duration) = Words::new(text, false).after() {
        return match duration {
            ..SECOND => Err(UNCLEAR.into()),
            SECOND..=LONGEST => Ok(Parsed::After(duration)),
            _ => Err(TOO_LONG.into()),
        };
    }
    let tokens = Words::new(text, false).tokens();
    if let [Token::Shift(time)] = tokens[..] {
        return Ok(Parsed::Shift(time));
    }
    let (mut which, mut also, mut part, mut time) = (None, None, None, None);
    let mut clear = true;
    for token in &tokens {
        clear &= match *token {
            Token::Which(found) => {
                if which.is_none() {
                    which = Some(found);
                    true
                } else if also.is_none()
                    && which.is_some_and(Which::is_one_shot)
                    && found.is_one_shot()
                {
                    // Check both dates in phrases like "tomorrow, Monday" in `resolve`.
                    also = Some(found);
                    true
                } else {
                    false
                }
            }
            Token::Part(found) => part.replace(found).is_none(),
            Token::Time(hour, minute) => time.replace((hour, minute)).is_none(),
            Token::Date | Token::Week | Token::Glue => true,
            _ => false,
        };
    }
    if part == Some(Noon) {
        time = time.or(Some((12, 0)));
    }
    let named = which.is_some_and(Which::is_one_shot);
    let odd = |token: &Token| match token {
        Token::Odd | Token::Before => true,
        Token::Date => !named,
        Token::Week => !named || plain(which) || plain(also),
        _ => false,
    };
    match time {
        _ if tokens.iter().any(odd) => Err(UNSUPPORTED.into()),
        Some((hour, minute)) if clear => Ok(Parsed::Clock(Clock {
            which,
            also,
            part,
            hour,
            minute,
        })),
        None if clear && which.is_some() => Err(WHAT_TIME.into()),
        _ => Err(UNCLEAR.into()),
    }
}

/// What the user has said about the time. The model has only pointed to it with `parsed`: it can leave out
/// something or add it. The latest of `said` comes last.
fn check(parsed: Parsed, said: &[String]) -> Result<Parsed, String> {
    let chinese = |c: char| ('\u{4e00}'..='\u{9fff}').contains(&c);
    if !said.iter().any(|text| text.contains(chinese)) {
        return Ok(without_guess(parsed, said));
    }
    let said: Vec<Vec<Token>> = said
        .iter()
        .map(|text| match Words::new(text, false).number() {
            // A number alone can answer "What time?".
            Some(hour) if bare(text).chars().all(is_numeral) && hour <= 24 => {
                vec![Token::Time(hour, 0)]
            }
            _ => Words::new(text, true).tokens(),
        })
        .collect();
    let clock = match parsed {
        Parsed::After(time) | Parsed::Shift(time) => return check_wait(time.abs(), &said),
        Parsed::Clock(clock) => clock,
    };
    let (at, found) = said
        .iter()
        .enumerate()
        .rev()
        .find_map(|(at, tokens)| Some((at, find(&clock, tokens)?)))
        .ok_or(MISHEARD)?;
    let tokens = &said[at];
    // Everything that belongs to this time.
    let near = |token: &Token| !matches!(token, Token::Other | Token::Wait(_) | Token::Shift(_));
    let begin = tokens[..found].iter().rposition(|token| !near(token));
    let begin = begin.map_or(0, |at| at + 1);
    let end = tokens[found..].iter().position(|token| !near(token));
    let end = end.map_or(tokens.len(), |at| found + at);
    let phrase = &tokens[begin..end];
    let shifted = |token: &Token| matches!(token, Token::Shift(_) | Token::Before);
    if phrase.contains(&Token::Odd) || tokens.iter().any(shifted) {
        return Err(EXACTLY.into());
    }
    let (days, parts) = (whiches(phrase), parts(phrase));
    let named = days.iter().any(|which| which.is_one_shot());
    let date = if days.is_empty() {
        &tokens[..end]
    } else {
        phrase
    };
    let odd = date.contains(&Token::Week) && days.iter().any(|day| plain(Some(*day)));
    let unnamed = !named
        && date
            .iter()
            .any(|it| matches!(it, Token::Date | Token::Week));
    if odd || unnamed {
        return Err(UNSUPPORTED.into());
    }
    let (hour, minute) = match tokens[found] {
        Token::Time(hour, minute) => (hour, minute),
        // "Noon" without an explicit hour.
        _ => (12, 0),
    };
    let around = [&tokens[..begin], &tokens[end..]].concat();
    // In "remind me at eight to buy Mid-Autumn mooncakes", the holiday can be part of the task.
    let about = |which: &Which| {
        matches!(which, Which::Holiday(..))
            && clock.which != Some(*which)
            && !whiches(&tokens[..begin]).contains(which)
    };
    let later = said[at + 1..].concat();
    // A short answer like "eight o'clock" can refer to an earlier request.
    let short = tokens
        .iter()
        .filter(|token| **token == Token::Other)
        .count()
        <= 2;
    let earlier = if short {
        said[..at].concat()
    } else {
        Vec::new()
    };

    let mut others = whiches(&later);
    if days.is_empty() {
        others.extend(whiches(&around).into_iter().filter(|which| !about(which)));
        others.extend(whiches(&earlier));
    }
    let (which, also) = match (clock.which, clock.also, &days[..]) {
        (Some(w1), Some(w2), days)
            if (days.contains(&w1) || others.contains(&w1))
                && (days.contains(&w2) || others.contains(&w2)) =>
        {
            (Some(w1), Some(w2))
        }
        (Some(which), _, days) if days.contains(&which) || others.contains(&which) => {
            (Some(which), None)
        }
        (_, _, [which]) => (Some(*which), None),
        (_, _, [w1, w2]) if w1.is_one_shot() && w2.is_one_shot() => (Some(*w1), Some(*w2)),
        (Some(Which::Every), _, []) if others.is_empty() => return Err(ONCE_OR_DAILY.into()),
        (Some(Which::Weekly(_)), _, []) if others.is_empty() => return Err(ONCE_OR_WEEKLY.into()),
        (_, _, []) if others.is_empty() => (None, None),
        // The day can belong to the time or to what it is about.
        _ => return Err(WHICH_DAY.into()),
    };
    let meant = match clock.part {
        Some(part) => hour_in(part, clock.hour).ok_or(UNCLEAR)?.0,
        None => clock.hour % 24,
    };
    let fits = |part: &Part| hour_in(*part, hour).is_some_and(|(hour, _)| hour == meant);
    let answer = self::parts(&later);
    let mut others = answer.clone();
    if days.is_empty() {
        others.extend(self::parts(&around));
        others.extend(self::parts(&earlier));
    }
    let known = clock.part.is_some() || !(1..=12).contains(&clock.hour);
    let part = match (&parts[..], &answer[..]) {
        ([part], _) if !known => Some(*part),
        _ if known && parts.iter().any(fits) => parts.into_iter().find(fits),
        ([_, _, ..], _) => return Err(EXACTLY.into()),
        _ if known && others.iter().any(fits) => others.into_iter().find(fits),
        ([part], _) => Some(*part),
        ([], [part]) => Some(*part),
        // It has been said, but maybe about something else, and the model has not named it.
        _ if !known && !others.is_empty() => return Err(which_half(hour, minute)),
        _ => None,
    };
    Ok(Parsed::Clock(Clock {
        which,
        also,
        part,
        hour,
        minute,
    }))
}

fn whiches(tokens: &[Token]) -> Vec<Which> {
    let which = |token: &Token| match token {
        Token::Which(which) => Some(*which),
        _ => None,
    };
    tokens.iter().filter_map(which).collect()
}

fn parts(tokens: &[Token]) -> Vec<Part> {
    let part = |token: &Token| match token {
        Token::Part(part) => Some(*part),
        _ => None,
    };
    tokens.iter().filter_map(part).collect()
}

/// Where the user names the time of this clock. If that is more than once, where most of it fits.
fn find(clock: &Clock, tokens: &[Token]) -> Option<usize> {
    let same = |(at, token): (usize, &Token)| {
        let same = match token {
            Token::Time(hour, minute) => hour % 12 == clock.hour % 12 && *minute == clock.minute,
            Token::Part(Noon) => {
                let followed = matches!(tokens.get(at + 1), Some(Token::Time(..)));
                clock.part == Some(Noon) && (clock.hour, clock.minute) == (12, 0) && !followed
            }
            _ => false,
        };
        same.then_some(at)
    };
    let found: Vec<_> = tokens.iter().enumerate().filter_map(same).collect();
    let meant = clock.part.and_then(|part| hour_in(part, clock.hour));
    let fitting = |at: &usize| {
        let before = &tokens[at.saturating_sub(4)..*at];
        // Not what belongs to the time before.
        let last = |token: &Token| matches!(token, Token::Time(..) | Token::Other);
        let begin = before.iter().rposition(last).map_or(0, |at| at + 1);
        let before = &before[begin..];
        let day = clock
            .which
            .is_some_and(|which| whiches(before).contains(&which));
        let part = meant.is_some_and(|(meant, _)| {
            let same =
                |part: &Part| hour_in(*part, clock.hour).is_some_and(|(hour, _)| hour == meant);
            parts(before).iter().any(same)
        });
        u8::from(day) + u8::from(part)
    };
    // The last one of the best.
    found.into_iter().max_by_key(fitting)
}

fn check_wait(time: i64, said: &[Vec<Token>]) -> Result<Parsed, String> {
    let mut odd = false;
    for tokens in said.iter().rev() {
        for (at, token) in tokens.iter().enumerate().rev() {
            match token {
                Token::Shift(shift) if shift.abs() == time => return Ok(Parsed::Shift(*shift)),
                Token::Wait(wait) if *wait == time => {
                    let near = [at.checked_sub(1), Some(at + 1)];
                    let near = near.into_iter().flatten();
                    if !near
                        .filter_map(|at| tokens.get(at))
                        .any(|one| matches!(one, Token::Odd | Token::Before))
                    {
                        return Ok(Parsed::After(time));
                    }
                    odd = true;
                }
                _ => {}
            }
        }
    }
    Err(if odd { EXACTLY } else { MISHEARD }.into())
}

/// For a user who types English: the program cannot follow the words, but the model must not guess whether
/// it is in the morning or in the evening.
fn without_guess(parsed: Parsed, said: &[String]) -> Parsed {
    let Parsed::Clock(mut clock) = parsed else {
        return parsed;
    };
    let text = said.last().map(|text| text.to_lowercase());
    let text = text.unwrap_or_default();
    let plain = text.replace("a.m", "am").replace("p.m", "pm");
    let named = plain
        .split(|c: char| !c.is_ascii_alphabetic())
        .any(|word| PARTS_IN_ENGLISH.iter().any(|(known, _)| *known == word));
    // 8 am, but not I am.
    let after_number = |word: &str| {
        plain.match_indices(word).any(|(at, _)| {
            let before = plain[..at]
                .trim_end()
                .ends_with(|c: char| c.is_ascii_digit());
            let after = plain[at + 2..].starts_with(|c: char| c.is_ascii_alphabetic());
            before && !after
        })
    };
    let named = named || after_number("am") || after_number("pm");
    let mut words = Words::new(&text, true);
    while !words.done() {
        // 20:00 leaves nothing open.
        if words
            .time()
            .is_some_and(|(hour, _)| !(1..=12).contains(&hour))
        {
            return parsed;
        }
        if !words.done() {
            words.1 += 1;
        }
    }
    if !named {
        clock.part = None;
        clock.hour = if clock.hour % 12 == 0 {
            12
        } else {
            clock.hour % 12
        };
    }
    Parsed::Clock(clock)
}

/// What the user wants to have changed about the time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Meant {
    When(When),
    /// So many milliseconds later than it was before, or sooner.
    Shift(i64),
}

/// When the reminder comes that is to be changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Before {
    /// There is none, or its day does not matter any more.
    Nothing,
    Daily,
    Weekly(u8),
    On(NaiveDateTime),
}

/// The time that the user means. `words` come from the model, and `said` are the last texts of the user.
/// An error is a question for the user.
pub fn read(
    words: &str,
    said: &[String],
    now: i64,
    local: NaiveDateTime,
    before: Before,
) -> Result<Meant, String> {
    let parsed = parse(words)?;
    let mut clock = match check(parsed, said)? {
        Parsed::After(duration) => return Ok(Meant::When(When::After(now + duration))),
        Parsed::Shift(time) => return Ok(Meant::Shift(time)),
        Parsed::Clock(clock) => clock,
    };
    let unsaid = clock.which.is_none();
    if let (None, Before::On(old)) = (clock.which, before) {
        // Whoever only names another hour means the same day. Midnight belongs to the evening before,
        // but at four somebody gets up.
        let evening = matches!(clock.part, Some(Evening | Night)) || clock.hour > 17;
        let early = i64::from(old.hour() < 4 && evening);
        let days = (old.date() - local.date()).num_days() - early;
        clock.which = u64::try_from(days)
            .ok()
            .filter(|days| *days > 0)
            .map(Which::Day);
    }
    let recurring = match before {
        Before::Daily => Some(Which::Every),
        Before::Weekly(mask) => Some(Which::Weekly(mask)),
        _ => None,
    };
    let when = resolve(clock, local, recurring)?;
    // The user has not said the day that the model names, so it must not make a difference.
    if let Parsed::Clock(Clock {
        which: Some(which), ..
    }) = parsed
        && unsaid
        && recurring.is_none()
        && resolve(
            Clock {
                which: Some(which),
                ..clock
            },
            local,
            recurring,
        )
        .as_ref()
            != Ok(&when)
    {
        return Err(WHICH_DAY.into());
    }
    Ok(Meant::When(when))
}

fn resolve(clock: Clock, local: NaiveDateTime, recurring: Option<Which>) -> Result<When, String> {
    let when = resolve_one(
        clock.which,
        clock.part,
        clock.hour,
        clock.minute,
        local,
        recurring,
    )?;
    if let (Some(also), When::At(primary)) = (clock.also, &when) {
        let secondary = resolve_one(
            Some(also),
            clock.part,
            clock.hour,
            clock.minute,
            local,
            None,
        )?;
        if secondary != When::At(*primary) {
            return Err(WHICH_DAY.into());
        }
    }
    Ok(when)
}

fn resolve_one(
    which: Option<Which>,
    part: Option<Part>,
    hour: u32,
    minute: u32,
    local: NaiveDateTime,
    recurring: Option<Which>,
) -> Result<When, String> {
    let today = local.date();
    let effective = which.or(recurring);
    let is_recurring = matches!(effective, Some(Which::Every | Which::Weekly(_)));

    // Check explicit AM/PM or 24-hour clock.
    let (hour, night) = match part {
        Some(part) => hour_in(part, hour).ok_or(UNCLEAR)?,
        None if (1..=12).contains(&hour) => {
            let both = if hour == 12 {
                [12, 24]
            } else {
                [hour, hour + 12]
            };
            let is_explicit_today = match which {
                None => !is_recurring,
                Some(Which::Day(0)) => true,
                Some(Which::Weekday(WeekScope::This, wd)) => wd == today.weekday(),
                _ => false,
            };
            if is_explicit_today {
                let at_today = |h: u32| {
                    let (d, h) = if h == 24 {
                        (today + Days::new(1), 0)
                    } else {
                        (today, h)
                    };
                    d.and_hms_opt(h, minute, 0).expect("checked before")
                };
                let mut left = both.into_iter().filter(|h| at_today(*h) > local);
                return match (left.next(), left.next()) {
                    (Some(h), None) => Ok(When::At(at_today(h))),
                    (None, _) if which.is_some() => Err(past(at_today(both[1]), local)),
                    _ => Err(which_half(hour, minute)),
                };
            }
            // Validate obviously impossible dates before asking AM/PM.
            if let Some(which) = which {
                validate_date(which, today)?;
            }
            return Err(which_half(hour, minute));
        }
        None => (hour % 24, hour == 24),
    };

    let clock_time = NaiveTime::from_hms_opt(hour % 24, minute, 0).expect("checked before");
    let night_roll = night || hour == 24;
    if let Some(Which::Every) = effective {
        return Ok(When::Daily {
            time: clock_time,
            next: next(clock_time, local),
        });
    }
    if let Some(Which::Weekly(mask)) = effective {
        let mask = if night_roll { shift_mask(mask) } else { mask };
        let days = mask_to_days(mask);
        let next = next_weekly(&days, clock_time, local);
        return Ok(When::Weekly {
            days,
            time: clock_time,
            next,
        });
    }
    let Some(which) = which else {
        return Ok(When::At(next(clock_time, local)));
    };

    let at_date = |base: NaiveDate| -> NaiveDateTime {
        // "Two tonight" rolls over to tomorrow unless it is already past midnight and before two.
        let begun = base == today && local.hour() < 6 && base.and_time(clock_time) > local;
        let date = if night_roll && !begun {
            base + Days::new(1)
        } else {
            base
        };
        date.and_time(clock_time)
    };

    let resolved = match which {
        Which::Every | Which::Weekly(_) => unreachable!(),
        Which::Day(days) => {
            let dt = at_date(today + Days::new(days));
            if dt > local {
                dt
            } else {
                return Err(past(dt, local));
            }
        }
        Which::Weekday(scope, wd) => {
            let today_wd = today.weekday().num_days_from_monday() as i64;
            let target_wd = wd.num_days_from_monday() as i64;
            match scope {
                WeekScope::This => {
                    let offset = target_wd - today_wd;
                    let base = if offset >= 0 {
                        today + Days::new(offset as u64)
                    } else {
                        today - Days::new((-offset) as u64)
                    };
                    let dt = at_date(base);
                    if dt > local {
                        dt
                    } else {
                        return Err(past(dt, local));
                    }
                }
                WeekScope::Next => {
                    let offset = (7 - today_wd + target_wd) as u64;
                    at_date(today + Days::new(offset))
                }
                WeekScope::Plain => {
                    let diff = (target_wd - today_wd).rem_euclid(7) as u64;
                    let dt = at_date(today + Days::new(diff));
                    if dt > local {
                        dt
                    } else {
                        at_date(today + Days::new(diff + 7))
                    }
                }
            }
        }
        Which::MonthDay(month, day) => {
            validate_date(which, today)?;
            let mut chosen = None;
            for add_year in 0..=8 {
                if let Some(base) = NaiveDate::from_ymd_opt(today.year() + add_year, month, day) {
                    let dt = at_date(base);
                    if dt > local {
                        chosen = Some(dt);
                        break;
                    }
                }
            }
            chosen.ok_or_else(|| invalid_month_day(month, day))?
        }
        Which::Holiday(year, holiday) => {
            let in_year = |add: i32| holiday.day(today.year() + add).map(at_date);
            let found = match year {
                Year::This => {
                    let time = in_year(0).ok_or(UNSUPPORTED)?;
                    if time > local {
                        Some(time)
                    } else if holiday.is_around_the_lunar_new_year() {
                        in_year(1)
                    } else {
                        return Err(past(time, local));
                    }
                }
                Year::Next => in_year(1),
                Year::Plain => (0..=1).filter_map(in_year).find(|time| *time > local),
            };
            found.ok_or(UNSUPPORTED)?
        }
        Which::DayOfMonth(day) => {
            validate_date(which, today)?;
            let mut year = today.year();
            let mut month = today.month();
            let mut chosen = None;
            for _ in 0..=12 {
                if let Some(base) = NaiveDate::from_ymd_opt(year, month, day) {
                    let dt = at_date(base);
                    if dt > local {
                        chosen = Some(dt);
                        break;
                    }
                }
                if month == 12 {
                    year += 1;
                    month = 1;
                } else {
                    month += 1;
                }
            }
            chosen.ok_or_else(|| invalid_day_of_month(day))?
        }
    };
    Ok(When::At(resolved))
}

fn validate_date(which: Which, today: NaiveDate) -> Result<(), String> {
    match which {
        Which::MonthDay(month, day) => {
            if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
                return Err(invalid_month_day(month, day));
            }
            let exists = (0..=8)
                .any(|add| NaiveDate::from_ymd_opt(today.year() + add, month, day).is_some());
            if !exists {
                return Err(invalid_month_day(month, day));
            }
            Ok(())
        }
        Which::DayOfMonth(day) => {
            if !(1..=31).contains(&day) {
                return Err(invalid_day_of_month(day));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn invalid_month_day(month: u32, day: u32) -> String {
    format!(
        "没有{}这一天，你再说一遍具体是哪天？",
        say::month_day(month, day)
    )
}

fn invalid_day_of_month(day: u32) -> String {
    let spoken = if day < 100 {
        say::number(day).replace('两', "二")
    } else {
        day.to_string()
    };
    format!("没有{spoken}号这一天，你再说一遍具体是哪天？")
}

/// Asks which of the two times it is that a clock with twelve hours shows.
fn which_half(hour: u32, minute: u32) -> String {
    let time = |hour: u32| NaiveTime::from_hms_opt(hour % 24, minute, 0).expect("checked before");
    let (first, second) = (say::time(time(hour)), say::time(time(hour + 12)));
    format!("是{first}，还是{second}？")
}

fn past(time: NaiveDateTime, local: NaiveDateTime) -> String {
    let (day, time) = (say::day(time.date(), local.date()), say::time(time.time()));
    format!("{day}{time}已经过了，你要定什么时候？")
}

/// The next time that the clock on the wall shows this.
pub fn next(time: NaiveTime, local: NaiveDateTime) -> NaiveDateTime {
    let today = local.date().and_time(time);
    if today > local {
        today
    } else {
        today + Days::new(1)
    }
}

/// The next matching weekday at `time` strictly after `local`.
pub fn next_weekly(days: &[Weekday], time: NaiveTime, local: NaiveDateTime) -> NaiveDateTime {
    let today = local.date();
    if days.contains(&today.weekday()) {
        let candidate = today.and_time(time);
        if candidate > local {
            return candidate;
        }
    }
    next_weekly_after_date(days, time, today)
}

/// The next matching weekday at `time` strictly after `date`.
pub fn next_weekly_after_date(days: &[Weekday], time: NaiveTime, date: NaiveDate) -> NaiveDateTime {
    for offset in 1..=7 {
        let day = date + Days::new(offset);
        if days.contains(&day.weekday()) {
            return day.and_time(time);
        }
    }
    // Defensive fallback if `days` were ever empty.
    (date + Days::new(1)).and_time(time)
}

/// Maximum number of days between consecutive occurrences in `days` (1..=7).
pub fn max_gap_days(days: &[Weekday]) -> i64 {
    let mut indices: Vec<i64> = days
        .iter()
        .map(|d| i64::from(d.num_days_from_monday()))
        .collect();
    indices.sort_unstable();
    indices.dedup();
    if indices.is_empty() {
        return 7;
    }
    let mut max_gap = 0;
    for i in 0..indices.len() {
        let cur = indices[i];
        let next = if i + 1 < indices.len() {
            indices[i + 1]
        } else {
            indices[0] + 7
        };
        max_gap = max_gap.max(next - cur);
    }
    max_gap
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn local(day: u32, hour: u32, minute: u32) -> NaiveDateTime {
        let date = NaiveDate::from_ymd_opt(2026, 12, day).unwrap();
        date.and_hms_opt(hour, minute, 0).unwrap()
    }

    fn ymd(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> NaiveDateTime {
        let date = NaiveDate::from_ymd_opt(year, month, day).unwrap();
        date.and_hms_opt(hour, minute, 0).unwrap()
    }

    /// The model passes on `words`, and the last texts of the user are `said`, one in each line.
    fn heard(words: &str, said: &str, now: NaiveDateTime) -> Result<When, String> {
        let said: Vec<_> = said.lines().map(String::from).collect();
        match read(words, &said, 0, now, Before::Nothing)? {
            Meant::When(when) => Ok(when),
            Meant::Shift(_) => Err("shift".into()),
        }
    }

    /// The model passes on exactly what the user has said.
    fn exactly(words: &str, now: NaiveDateTime) -> Result<When, String> {
        heard(words, &format!("{words}叫我"), now)
    }

    #[test]
    fn reads_how_long_to_wait() {
        for (words, minutes) in [
            ("十分钟后", 10.),
            ("10 分钟以后", 10.),
            ("再过五分钟", 5.),
            ("半小时后", 30.),
            ("半个小时", 30.),
            ("一个半小时后", 90.),
            ("一小时二十分钟后", 80.),
            ("两个小时零五分钟后", 125.),
            ("一刻钟后", 15.),
            ("一百二十分钟后", 120.),
            ("两分半钟后", 2.5),
            ("三十秒后", 0.5),
            ("俩小时以后", 120.),
            ("1.5小时后", 90.),
            ("一点五小时后", 90.),
            ("两点五分钟后", 2.5),
        ] {
            let time = When::After((minutes * MINUTE as f64) as i64);
            assert_eq!(exactly(words, local(27, 9, 0)), Ok(time), "{words}");
        }
        for words in [
            "五六分钟后",
            "几分钟后",
            "一会儿",
            "零分钟后",
            "一百五分钟后",
            "",
        ] {
            assert!(exactly(words, local(27, 9, 0)).is_err(), "{words}");
        }
        assert_eq!(exactly("九天后", local(27, 9, 0)), Err(UNSUPPORTED.into()));
        assert_eq!(exactly("两百小时后", local(27, 9, 0)), Err(TOO_LONG.into()));
    }

    #[test]
    fn reads_the_time_of_day() {
        for (words, now, time) in [
            ("明天早上八点", local(27, 9, 0), local(28, 8, 0)),
            ("明天早上八点五分", local(27, 9, 0), local(28, 8, 5)),
            ("下午三点五分", local(27, 9, 0), local(27, 15, 5)),
            ("明早八点半", local(27, 9, 0), local(28, 8, 30)),
            ("今天下午三点一刻", local(27, 9, 0), local(27, 15, 15)),
            ("今晚八点零五分", local(27, 9, 0), local(27, 20, 5)),
            ("晚上8：30", local(27, 9, 0), local(27, 20, 30)),
            ("20:00", local(27, 9, 0), local(27, 20, 0)),
            ("明天中午", local(27, 9, 0), local(28, 12, 0)),
            ("中午十二点", local(27, 9, 0), local(27, 12, 0)),
            ("中午一点", local(27, 9, 0), local(27, 13, 0)),
            ("今晚十二点", local(27, 9, 0), local(28, 0, 0)),
            ("今天半夜两点", local(27, 23, 0), local(28, 2, 0)),
            ("今天半夜两点", local(27, 1, 0), local(27, 2, 0)),
            ("明天凌晨两点", local(27, 9, 0), local(28, 2, 0)),
            ("明天周一早上八点", local(27, 9, 0), local(28, 8, 0)),
            ("后天上午十点", local(27, 9, 0), local(29, 10, 0)),
            ("大后天早上八点", local(27, 9, 0), local(30, 8, 0)),
            ("早上八点", local(27, 9, 0), local(28, 8, 0)),
            // Only one of the two is still to come.
            ("八点", local(27, 9, 0), local(27, 20, 0)),
            ("今天八点", local(27, 9, 0), local(27, 20, 0)),
        ] {
            assert_eq!(exactly(words, now), Ok(When::At(time)), "{words}");
        }
        for (words, next) in [
            ("每天早上八点", local(28, 8, 0)),
            ("每晚九点半", local(27, 21, 30)),
            ("每天中午", local(27, 12, 0)),
        ] {
            let daily = When::Daily {
                time: next.time(),
                next,
            };
            assert_eq!(exactly(words, local(27, 9, 0)), Ok(daily), "{words}");
        }
    }

    #[test]
    fn asks_if_the_time_is_not_clear() {
        let asks = |words: &str, now, part: &str| {
            let question = exactly(words, now).unwrap_err();
            assert!(question.contains(part), "{words}: {question}");
        };
        asks("明天八点", local(27, 9, 0), "是早上八点，还是晚上八点？");
        asks(
            "每天七点半",
            local(27, 9, 0),
            "是早上七点半，还是晚上七点半？",
        );
        asks("八点", local(27, 7, 0), "是早上八点，还是晚上八点？");
        asks("八点", local(27, 22, 0), "是早上八点，还是晚上八点？");
        asks("十二点", local(27, 9, 0), "是中午十二点，还是凌晨零点？");
        asks("今天上午八点", local(27, 9, 0), "已经过了");
        asks("今天八点", local(27, 21, 0), "已经过了");
        asks("下下周一早上八点", local(27, 9, 0), "只会定");
        asks("上周一早上八点", local(27, 9, 0), "只会定");
        asks("下周早上八点", local(27, 9, 0), "只会定");
        asks("每周早上八点", local(27, 9, 0), "只会定");
        asks("周末早上八点", local(27, 9, 0), "只会定");
        asks("非工作日早上八点", local(27, 9, 0), "只会定");
        asks("每月5号早上八点", local(27, 9, 0), "只会定");
        asks("每个工作日", local(27, 9, 0), "几点");
        asks("每周一", local(27, 9, 0), "几点");
        asks("每周二和周四", local(27, 9, 0), "几点");
        asks("每周二三点", local(27, 9, 0), "是凌晨三点，还是下午三点？");
        asks(
            "每个工作日九点",
            local(27, 9, 0),
            "是上午九点，还是晚上九点？",
        );
        asks("下周一", local(27, 9, 0), "几点");
        asks("3月5号", local(27, 9, 0), "几点");
        asks("15号", local(27, 9, 0), "几点");
        asks("2月30号早上八点", local(27, 9, 0), "没有二月三十号");
        asks("4月31号早上八点", local(27, 9, 0), "没有四月三十一号");
        asks("13月1号早上八点", local(27, 9, 0), "没有十三月一号");
        asks("32号早上八点", local(27, 9, 0), "没有三十二号");
        asks("明天周三早上八点", local(27, 9, 0), "哪一天");
        asks("上午十五点", local(27, 9, 0), "没听明白");
    }

    #[test]
    fn reads_weekdays_and_calendar_dates() {
        let ymd = |y: i32, m: u32, d: u32, h: u32, min: u32| {
            NaiveDate::from_ymd_opt(y, m, d)
                .unwrap()
                .and_hms_opt(h, min, 0)
                .unwrap()
        };
        // 2026-12-27 is Sunday; 2026-12-28 is Monday; 2026-12-30 is Wednesday.
        let sun = ymd(2026, 12, 27, 9, 0);
        let mon = ymd(2026, 12, 28, 9, 0);
        let wed = ymd(2026, 12, 30, 9, 0);
        let feb = ymd(2026, 2, 10, 9, 0);

        for (words, now, expected) in [
            // Next week (cross-month & cross-year).
            ("下周一早上八点", sun, ymd(2026, 12, 28, 8, 0)),
            ("下周日早上八点", sun, ymd(2027, 1, 3, 8, 0)),
            ("下周一早上八点", mon, ymd(2027, 1, 4, 8, 0)),
            ("下个星期三下午两点", wed, ymd(2027, 1, 6, 14, 0)),
            ("下礼拜五晚上七点", wed, ymd(2027, 1, 8, 19, 0)),
            // The week twice.
            ("下周周三早上九点", mon, ymd(2027, 1, 6, 9, 0)),
            ("下周的周三早上九点", mon, ymd(2027, 1, 6, 9, 0)),
            ("下个星期的星期三早上九点", mon, ymd(2027, 1, 6, 9, 0)),
            ("这周周三早上九点", mon, ymd(2026, 12, 30, 9, 0)),
            // This week (later this week, cross-year, same day not yet passed).
            ("这周五早上八点", wed, ymd(2027, 1, 1, 8, 0)),
            ("本周三晚上八点", wed, ymd(2026, 12, 30, 20, 0)),
            ("这周一晚上八点", mon, ymd(2026, 12, 28, 20, 0)),
            ("这周一八点", mon, ymd(2026, 12, 28, 20, 0)),
            // Unqualified weekday (upcoming, same day not passed, same day already passed -> next week).
            ("周二早上八点", sun, ymd(2026, 12, 29, 8, 0)),
            ("星期天晚上八点", sun, ymd(2026, 12, 27, 20, 0)),
            ("周日早上八点", sun, ymd(2027, 1, 3, 8, 0)),
            ("周一晚上八点", mon, ymd(2026, 12, 28, 20, 0)),
            ("周一早上八点", mon, ymd(2027, 1, 4, 8, 0)),
            // Month + day (cross-year, same day not passed, same day passed -> next year, leap year).
            ("3月5号早上八点", sun, ymd(2027, 3, 5, 8, 0)),
            ("3 月 5 日下午三点", sun, ymd(2027, 3, 5, 15, 0)),
            ("十二月三十一号晚上九点", sun, ymd(2026, 12, 31, 21, 0)),
            ("12月27号晚上八点", sun, ymd(2026, 12, 27, 20, 0)),
            ("12月27号早上八点", sun, ymd(2027, 12, 27, 8, 0)),
            ("2月29号早上八点", sun, ymd(2028, 2, 29, 8, 0)),
            // Day of month only (same month, cross-month & cross-year, same day passed, 31st skips Feb).
            ("29号早上八点", sun, ymd(2026, 12, 29, 8, 0)),
            ("5号早上八点", sun, ymd(2027, 1, 5, 8, 0)),
            ("27号晚上八点", sun, ymd(2026, 12, 27, 20, 0)),
            ("27号早上八点", sun, ymd(2027, 1, 27, 8, 0)),
            ("31号早上八点", feb, ymd(2026, 3, 31, 8, 0)),
        ] {
            assert_eq!(exactly(words, now), Ok(When::At(expected)), "{words}");
        }

        // Not the Wednesday of this week.
        for words in ["下下周周三早上九点", "两周后的周三早上九点"] {
            assert_eq!(exactly(words, mon), Err(UNSUPPORTED.into()), "{words}");
        }
        assert_eq!(
            heard("下周三早上九点", "下周周三早上九点叫我", mon),
            Ok(When::At(ymd(2027, 1, 6, 9, 0)))
        );

        // An explicit "this week" can refer to a day or time that has already passed.
        assert!(
            exactly("这周一早上八点", wed)
                .unwrap_err()
                .contains("已经过了")
        );
        assert!(
            exactly("这周一早上八点", mon)
                .unwrap_err()
                .contains("已经过了")
        );
        // Unqualified weekday on same day without AM/PM asks instead of guessing.
        assert!(
            exactly("周一八点", mon)
                .unwrap_err()
                .contains("是早上八点，还是晚上八点？")
        );
        // Calendar date without AM/PM asks.
        assert!(
            exactly("3月5号八点", sun)
                .unwrap_err()
                .contains("是早上八点，还是晚上八点？")
        );
        // Multi-turn: date first, time later.
        assert_eq!(
            heard("下周一早上九点", "下周一提醒我开会\n早上九点", mon),
            Ok(When::At(ymd(2027, 1, 4, 9, 0)))
        );
        assert_eq!(
            heard("3月5号早上八点", "3月5号叫我\n八点\n早上", sun),
            Ok(When::At(ymd(2027, 3, 5, 8, 0)))
        );
    }

    #[test]
    fn only_the_words_of_the_user_count() {
        let morning = local(27, 9, 0);
        let early = local(27, 7, 0);
        let at = |day, hour, minute| Ok(When::At(local(day, hour, minute)));
        for (words, said, now, time) in [
            // Another way to write the same.
            ("明天15:00", "明天下午三点叫我", morning, at(28, 15, 0)),
            (
                "10分钟后",
                "过十分钟喊我一声",
                morning,
                Ok(When::After(10 * MINUTE)),
            ),
            (
                "10分钟后",
                "in 10 minutes",
                morning,
                Ok(When::After(10 * MINUTE)),
            ),
            ("明天晚上八点", "tomorrow 8 pm", morning, at(28, 20, 0)),
            ("明天早上八点", "明早八点叫我", morning, at(28, 8, 0)),
            // The model has left out something, or changed it.
            ("早上八点", "明天早上八点叫我", early, at(28, 8, 0)),
            ("明天晚上八点", "明天早上八点叫我", morning, at(28, 8, 0)),
            ("明天早上八点", "早上八点叫我", morning, at(28, 8, 0)),
            // More than one time.
            (
                "今晚九点",
                "明早八点要开会，今晚九点提醒我准备",
                morning,
                at(27, 21, 0),
            ),
            (
                "明天早上八点",
                "昨天早上八点没叫我，明天早上八点叫我",
                morning,
                at(28, 8, 0),
            ),
            // A number after the time is no minute.
            (
                "明天早上八点",
                "明天早上八点一起开会",
                morning,
                at(28, 8, 0),
            ),
            ("下午三点", "下午三点两个人来面试", morning, at(27, 15, 0)),
            (
                "下午三点",
                "下午三点，3号会议室开会",
                morning,
                at(27, 15, 0),
            ),
            (
                "晚上八点",
                "晚上八点提醒我交5月的报表",
                morning,
                at(27, 20, 0),
            ),
            // Two in one sentence.
            (
                "明天晚上八点",
                "明天早上八点和晚上八点各叫我一次",
                morning,
                at(28, 20, 0),
            ),
            (
                "明天早上八点",
                "明天早上八点和晚上八点各叫我一次",
                morning,
                at(28, 8, 0),
            ),
            (
                "明天早上六点",
                "明天和后天早上六点叫我",
                morning,
                at(28, 6, 0),
            ),
            (
                "后天早上六点",
                "明天、后天早上六点叫我",
                morning,
                at(29, 6, 0),
            ),
            ("明天晚上八点", "明天早晚八点叫我", morning, at(28, 20, 0)),
            (
                "明天早上九点",
                "明天早上八点和九点叫我",
                morning,
                at(28, 9, 0),
            ),
            ("下午三点", "下午三点提醒我前往机场", morning, at(27, 15, 0)),
            (
                "明天晚上八点",
                "I am busy, remind me tomorrow at 8 p.m.",
                morning,
                at(28, 20, 0),
            ),
            // The answers of the user belong together.
            (
                "明天早上八点",
                "明天叫我起床\n八\n早上",
                morning,
                at(28, 8, 0),
            ),
            (
                "明天上午八点",
                "明天上午提醒我\n八点",
                morning,
                at(28, 8, 0),
            ),
            (
                "明天早上八点",
                "早上八点提醒我明天开会\n明天",
                morning,
                at(28, 8, 0),
            ),
        ] {
            assert_eq!(heard(words, said, now), time, "{words} | {said}");
        }
        for (words, said, now, question) in [
            ("明天早上八点", "明天八点叫我", morning, "是早上八点"),
            ("明天20:00", "明天八点叫我", morning, "是早上八点"),
            (
                "明天早上八点",
                "早上好\n明天八点叫我",
                morning,
                "是早上八点",
            ),
            (
                "明天晚上八点",
                "今天晚上吃什么\n明天八点叫我",
                morning,
                "是早上八点",
            ),
            ("明天上午八点", "tomorrow at 8", morning, "是早上八点"),
            (
                "明天早上八点",
                "I am busy, remind me tomorrow at 8",
                morning,
                "是早上八点",
            ),
            (
                "明天早上八点",
                "tomorrow at 8 to call the team",
                morning,
                "是早上八点",
            ),
            ("二十分钟后", "十分钟后叫我", morning, "没听准"),
            ("5小时后", "1.5小时后叫我", morning, "没听准"),
            ("明天早上九点", "明天早上八点叫我", morning, "没听准"),
            ("每天早上八点", "早上八点叫我", morning, "是每天都提醒"),
            ("八点", "早上叫我\n八点", morning, "是早上八点"),
            ("八点", "早上叫我起床，八点", morning, "是早上八点"),
            // The model has worked out the day itself.
            ("大后天早上八点", "三天后早上八点叫我", morning, "只会定"),
            ("后天早上八点", "周二提醒我早上八点出门", morning, "哪一天"),
            ("每周一早上八点", "早上八点叫我", morning, "是按周重复提醒"),
            // The model knows the day from somewhere else.
            ("明天下午四点", "改成下午四点", morning, "哪一天"),
            (
                "下午两点五十",
                "明天下午三点开会，提前十分钟提醒我\n下午两点五十",
                morning,
                "哪一天",
            ),
            // Something changes the time.
            ("明天晚上八点", "明天最晚八点叫我", morning, "具体"),
            (
                "下午三点",
                "下午三点开会，开会前十分钟叫我",
                morning,
                "具体",
            ),
            ("下午三点", "下午三点开会前十分钟叫我", morning, "具体"),
            (
                "明天早上八点",
                "明天早上八点的飞机，提前一天提醒我",
                morning,
                "具体",
            ),
            ("早上八点", "明天早上差十分八点叫我", morning, "具体"),
            ("早上八点", "明天早上八点差十分叫我", morning, "具体"),
            ("早上八点", "明天早上八点前叫我", morning, "具体"),
            ("十分钟后", "开会前十分钟叫我", morning, "具体"),
            ("半小时后", "每半小时叫我一次", morning, "具体"),
            (
                "十分钟后",
                "明天下午三点开会，提前十分钟提醒我",
                morning,
                "shift",
            ),
            (
                "明天下午三点",
                "明天下午三点开会，提前十分钟提醒我",
                morning,
                "具体",
            ),
            ("早上八点", "明天提醒我早上八点出门", early, "哪一天"),
        ] {
            let answer = heard(words, said, now);
            let answer = answer.expect_err(&format!("{words} | {said}"));
            assert!(answer.contains(question), "{words} | {said}: {answer}");
        }
    }

    #[test]
    fn reads_weekly_and_weekday_recurrence() {
        let ymd = |y: i32, m: u32, d: u32, h: u32, min: u32| {
            NaiveDate::from_ymd_opt(y, m, d)
                .unwrap()
                .and_hms_opt(h, min, 0)
                .unwrap()
        };
        // 2026-12-27 is Sunday, 2026-12-28 is Monday, 2026-12-29 is Tuesday, 2026-12-31 is Thursday.
        let sun = ymd(2026, 12, 27, 9, 0);
        let mon = ymd(2026, 12, 28, 9, 0);
        let fri = ymd(2027, 1, 1, 10, 0);
        let workdays = vec![
            Weekday::Mon,
            Weekday::Tue,
            Weekday::Wed,
            Weekday::Thu,
            Weekday::Fri,
        ];

        for (words, now, days, expected) in [
            (
                "每个工作日早上九点",
                sun,
                workdays.clone(),
                ymd(2026, 12, 28, 9, 0),
            ),
            (
                "每工作日早上九点",
                mon,
                workdays.clone(),
                ymd(2026, 12, 29, 9, 0),
            ),
            (
                "工作日早上九点",
                fri,
                workdays.clone(),
                ymd(2027, 1, 4, 9, 0),
            ),
            (
                "每周一到周五早上九点",
                sun,
                workdays.clone(),
                ymd(2026, 12, 28, 9, 0),
            ),
            (
                "周一到周五早上九点",
                sun,
                workdays.clone(),
                ymd(2026, 12, 28, 9, 0),
            ),
            (
                "每周一下午三点",
                sun,
                vec![Weekday::Mon],
                ymd(2026, 12, 28, 15, 0),
            ),
            (
                "每星期一下午三点",
                mon,
                vec![Weekday::Mon],
                ymd(2026, 12, 28, 15, 0),
            ),
            (
                "每礼拜天晚上八点",
                sun,
                vec![Weekday::Sun],
                ymd(2026, 12, 27, 20, 0),
            ),
            (
                "每逢周五上午十点",
                sun,
                vec![Weekday::Fri],
                ymd(2027, 1, 1, 10, 0),
            ),
            (
                "每周二和周四上午十点",
                sun,
                vec![Weekday::Tue, Weekday::Thu],
                ymd(2026, 12, 29, 10, 0),
            ),
            (
                "每周二、周四上午十点",
                sun,
                vec![Weekday::Tue, Weekday::Thu],
                ymd(2026, 12, 29, 10, 0),
            ),
            (
                "每周二和每周四上午十点",
                sun,
                vec![Weekday::Tue, Weekday::Thu],
                ymd(2026, 12, 29, 10, 0),
            ),
            (
                "每周一三五早上九点",
                sun,
                vec![Weekday::Mon, Weekday::Wed, Weekday::Fri],
                ymd(2026, 12, 28, 9, 0),
            ),
            (
                "每周二四六晚上八点",
                sun,
                vec![Weekday::Tue, Weekday::Thu, Weekday::Sat],
                ymd(2026, 12, 29, 20, 0),
            ),
            (
                "每个周末上午十点",
                mon,
                vec![Weekday::Sat, Weekday::Sun],
                ymd(2027, 1, 2, 10, 0),
            ),
            (
                "每周末上午十点",
                sun,
                vec![Weekday::Sat, Weekday::Sun],
                ymd(2026, 12, 27, 10, 0),
            ),
            (
                "每周二15:00",
                sun,
                vec![Weekday::Tue],
                ymd(2026, 12, 29, 15, 0),
            ),
        ] {
            let expected = When::Weekly {
                days,
                time: expected.time(),
                next: expected,
            };
            assert_eq!(exactly(words, now), Ok(expected), "{words}");
        }

        // All 7 days normalizes to Daily.
        assert_eq!(
            exactly("每周一到周日早上八点", sun),
            Ok(When::Daily {
                time: NaiveTime::from_hms_opt(8, 0, 0).unwrap(),
                next: ymd(2026, 12, 28, 8, 0),
            })
        );

        // Multi-turn & model-recovery checks.
        assert_eq!(
            heard("每个工作日早上九点", "每个工作日叫我\n早上九点", sun),
            Ok(When::Weekly {
                days: workdays.clone(),
                time: NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
                next: ymd(2026, 12, 28, 9, 0),
            })
        );
        assert_eq!(
            heard(
                "每周二和周四晚上八点",
                "每周二和周四提醒我\n八点\n晚上",
                sun
            ),
            Ok(When::Weekly {
                days: vec![Weekday::Tue, Weekday::Thu],
                time: NaiveTime::from_hms_opt(20, 0, 0).unwrap(),
                next: ymd(2026, 12, 29, 20, 0),
            })
        );
        // Use the user's "every Monday" even when the model returns "every day".
        assert_eq!(
            heard("每天早上八点", "每周一早上八点叫我", sun),
            Ok(When::Weekly {
                days: vec![Weekday::Mon],
                time: NaiveTime::from_hms_opt(8, 0, 0).unwrap(),
                next: ymd(2026, 12, 28, 8, 0),
            })
        );
    }

    #[test]
    fn holidays_fall_on_the_published_days() {
        // Hong Kong Observatory, Gregorian-Lunar Calendar Conversion Table of each year,
        // https://www.hko.gov.hk/tc/gts/time/calendar/text/files/T2026c.txt
        let names = [
            "除夕",
            "春节",
            "元宵节",
            "清明节",
            "端午节",
            "七夕",
            "中秋节",
            "重阳节",
        ];
        for (year, dates) in [
            (
                2024,
                [
                    (2, 9),
                    (2, 10),
                    (2, 24),
                    (4, 4),
                    (6, 10),
                    (8, 10),
                    (9, 17),
                    (10, 11),
                ],
            ),
            (
                2025,
                [
                    (1, 28),
                    (1, 29),
                    (2, 12),
                    (4, 4),
                    (5, 31),
                    (8, 29),
                    (10, 6),
                    (10, 29),
                ],
            ),
            (
                2026,
                [
                    (2, 16),
                    (2, 17),
                    (3, 3),
                    (4, 5),
                    (6, 19),
                    (8, 19),
                    (9, 25),
                    (10, 18),
                ],
            ),
            (
                2027,
                [
                    (2, 5),
                    (2, 6),
                    (2, 20),
                    (4, 5),
                    (6, 9),
                    (8, 8),
                    (9, 15),
                    (10, 8),
                ],
            ),
            (
                2028,
                [
                    (1, 25),
                    (1, 26),
                    (2, 9),
                    (4, 4),
                    (5, 28),
                    (8, 26),
                    (10, 3),
                    (10, 26),
                ],
            ),
        ] {
            let now = ymd(year, 1, 1, 0, 0);
            for (name, (month, day)) in names.into_iter().zip(dates) {
                let words = format!("今年{name}上午九点");
                let time = When::At(ymd(year, month, day, 9, 0));
                assert_eq!(exactly(&words, now), Ok(time), "{year} {name}");
            }
        }
    }

    #[test]
    fn reads_holidays() {
        let now = local(29, 9, 0);
        for (words, time) in [
            ("元旦当天上午十一点", ymd(2027, 1, 1, 11, 0)),
            ("明年元旦上午十一点", ymd(2027, 1, 1, 11, 0)),
            ("情人节晚上七点", ymd(2027, 2, 14, 19, 0)),
            ("妇女节早上八点", ymd(2027, 3, 8, 8, 0)),
            ("劳动节早上八点", ymd(2027, 5, 1, 8, 0)),
            ("五一早上八点", ymd(2027, 5, 1, 8, 0)),
            ("明年五一劳动节早上八点", ymd(2027, 5, 1, 8, 0)),
            ("六一儿童节早上八点", ymd(2027, 6, 1, 8, 0)),
            ("国庆节那天早上八点", ymd(2027, 10, 1, 8, 0)),
            ("十一早上八点", ymd(2027, 10, 1, 8, 0)),
            ("平安夜晚上八点", ymd(2027, 12, 24, 20, 0)),
            ("圣诞节的早上八点", ymd(2027, 12, 25, 8, 0)),
            ("除夕夜八点", ymd(2027, 2, 5, 20, 0)),
            ("除夕夜里十一点", ymd(2027, 2, 5, 23, 0)),
            ("除夕晚上十二点", ymd(2027, 2, 6, 0, 0)),
            // It is still to come in the lunar year that has not ended.
            ("今年除夕晚上八点", ymd(2027, 2, 5, 20, 0)),
            ("大年初一早上八点", ymd(2027, 2, 6, 8, 0)),
        ] {
            assert_eq!(exactly(words, now), Ok(When::At(time)), "{words}");
        }
        // On the day itself, until the time has passed.
        let holiday = ymd(2027, 1, 1, 9, 0);
        assert_eq!(
            exactly("元旦上午十一点", holiday),
            Ok(When::At(ymd(2027, 1, 1, 11, 0)))
        );
        assert_eq!(
            exactly("元旦早上八点", holiday),
            Ok(When::At(ymd(2028, 1, 1, 8, 0)))
        );
        // Without a time, or without the half of the day, he asks as for any other date.
        assert_eq!(exactly("中秋节", now), Err(WHAT_TIME.into()));
        assert_eq!(exactly("五一", now), Err(WHAT_TIME.into()));
        assert_eq!(exactly("元旦八点", now), Err(which_half(8, 0)));
        assert!(
            exactly("今年国庆早上八点", now)
                .unwrap_err()
                .contains("已经过了")
        );
        assert_eq!(exactly("中秋节前早上八点", now), Err(UNSUPPORTED.into()));
    }

    #[test]
    fn eleven_and_other_numbers_are_no_holidays() {
        let now = local(29, 9, 0);
        for (words, said, time) in [
            ("今晚十一点", "今晚十一点叫我", local(29, 23, 0)),
            ("上午十一点", "上午十一点叫我", local(29, 11, 0)),
            (
                "十一号早上八点",
                "十一号早上八点叫我",
                ymd(2027, 1, 11, 8, 0),
            ),
            (
                "十一月十一号早上八点",
                "十一月十一号早上八点叫我",
                ymd(2027, 11, 11, 8, 0),
            ),
            // What the reminder is about can name a holiday too.
            ("晚上八点", "晚上八点提醒我买中秋月饼", local(29, 20, 0)),
            ("晚上八点", "晚上八点提醒我抢春节的票", local(29, 20, 0)),
            (
                "明天早上八点",
                "明天早上八点提醒我买圣诞礼物",
                local(30, 8, 0),
            ),
        ] {
            assert_eq!(heard(words, said, now), Ok(When::At(time)), "{said}");
        }
        assert!(exactly("双十一晚上八点", now).is_err());
        assert_eq!(exactly("十一二点", now), Err(UNCLEAR.into()));
        let friday = When::Weekly {
            days: vec![Weekday::Fri],
            time: NaiveTime::from_hms_opt(8, 0, 0).unwrap(),
            next: ymd(2027, 1, 1, 8, 0),
        };
        assert_eq!(exactly("每周五一早八点", now), Ok(friday));
        // The model may leave out the year that the user has said, but not the holiday.
        assert_eq!(
            heard(
                "国庆早上八点",
                "明年国庆早上八点叫我",
                ymd(2027, 3, 1, 9, 0)
            ),
            Ok(When::At(ymd(2028, 10, 1, 8, 0)))
        );
        assert_eq!(
            heard("晚上八点", "中秋节提醒我给爸妈打电话\n晚上八点", now),
            Err(WHICH_DAY.into())
        );
    }
}
