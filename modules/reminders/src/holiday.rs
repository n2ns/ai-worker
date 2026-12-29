//! The holidays that people name instead of a date.

use chrono::{Days, NaiveDate};
use lunar_lite::{LunarDate, SolarTerm, lunar_to_solar, solar_term_datetime};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holiday {
    NewYear,
    Valentine,
    Women,
    Qingming,
    Labour,
    Children,
    National,
    ChristmasEve,
    Christmas,
    NewYearsEve,
    Spring,
    Lantern,
    DragonBoat,
    Qixi,
    MidAutumn,
    DoubleNinth,
}
use Holiday::*;

/// Match longer names before their prefixes. Handle numeric names for May Day,
/// Children's Day and National Day separately because they can occur inside numbers.
pub const NAMES: [(&str, Holiday); 33] = [
    ("元旦节", NewYear),
    ("元旦", NewYear),
    ("情人节", Valentine),
    ("三八妇女节", Women),
    ("三八节", Women),
    ("妇女节", Women),
    ("清明节", Qingming),
    ("清明", Qingming),
    ("劳动节", Labour),
    ("儿童节", Children),
    ("国庆节", National),
    ("国庆", National),
    ("平安夜", ChristmasEve),
    ("圣诞夜", ChristmasEve),
    ("圣诞节", Christmas),
    ("圣诞", Christmas),
    ("大年三十", NewYearsEve),
    ("大年夜", NewYearsEve),
    ("除夕", NewYearsEve),
    ("大年初一", Spring),
    ("正月初一", Spring),
    ("春节", Spring),
    ("正月十五", Lantern),
    ("元宵节", Lantern),
    ("元宵", Lantern),
    ("端午节", DragonBoat),
    ("端午", DragonBoat),
    ("七夕节", Qixi),
    ("七夕", Qixi),
    ("中秋节", MidAutumn),
    ("中秋", MidAutumn),
    ("重阳节", DoubleNinth),
    ("重阳", DoubleNinth),
];

pub const NUMBERS: [(&str, Holiday); 3] =
    [("五一", Labour), ("六一", Children), ("十一", National)];

impl Holiday {
    /// The day in this Gregorian year. None in a year that the calendar does not know.
    ///
    /// The lunar calendar and the solar terms come from the crate `lunar-lite`. The tests compare it with the
    /// tables that the Hong Kong Observatory publishes.
    pub fn day(self, year: i32) -> Option<NaiveDate> {
        let date = |month, day| NaiveDate::from_ymd_opt(year, month, day);
        // A leap month repeats the number of the month before, and the holidays are in the first of the two.
        let lunar = |month, day| {
            let is_leap_month = false;
            let date = lunar_to_solar(LunarDate {
                year,
                month,
                day,
                is_leap_month,
            })
            .ok()?;
            NaiveDate::from_ymd_opt(date.year, date.month.into(), date.day.into())
        };
        match self {
            NewYear => date(1, 1),
            Valentine => date(2, 14),
            Women => date(3, 8),
            Qingming => {
                let term = solar_term_datetime(year, SolarTerm::QingMing).ok()?.date;
                date(term.month.into(), term.day.into())
            }
            Labour => date(5, 1),
            Children => date(6, 1),
            National => date(10, 1),
            ChristmasEve => date(12, 24),
            Christmas => date(12, 25),
            NewYearsEve => Some(lunar(1, 1)? - Days::new(1)),
            Spring => lunar(1, 1),
            Lantern => lunar(1, 15),
            DragonBoat => lunar(5, 5),
            Qixi => lunar(7, 7),
            MidAutumn => lunar(8, 15),
            DoubleNinth => lunar(9, 9),
        }
    }

    /// Near Lunar New Year, "this year" can refer to the lunar year for these holidays.
    pub fn is_around_the_lunar_new_year(self) -> bool {
        matches!(self, NewYearsEve | Spring | Lantern)
    }
}
