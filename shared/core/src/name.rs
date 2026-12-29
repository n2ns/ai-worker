//! What the user calls him, and how it can come out of the recognizer.
//!
//! The recognizer may transcribe a name using homophones, digits or a mix of scripts.
//! So names are compared by their sound. Chinese characters become pinyin without tones, and both this and
//! other words become letters that stand for about the same sounds.

use pinyin::{Pinyin, ToPinyin};
use std::iter;

/// The name that he has unless the user chooses another one.
pub const USUAL: &str = "老六";

/// How different the letters of a call may be from those of the name, in half letters per letter. This is
/// for calls that come out in letters.
const LIMIT: f32 = 0.3;
/// For two-character Chinese names, both syllables must match closely enough
/// to avoid mistaking "Lao Li" for "Lao Liu".
const CHINESE_LIMIT: f32 = 0.2;
/// Require enough distinct sounds to avoid false matches for names like "Ah Hua"
/// and "Ya Ya". Each consonant counts twice, as in `alone`.
const SHORTEST: f32 = 6.0;
/// The most letters of a name that can be called twice in one go.
const LONGEST: usize = 18;
/// Characters with several readings do not make more names than this.
const READINGS: usize = 8;

/// Keep only common alternative pronunciations. Allowing the rare reading "hao"
/// for "niu" would let "hao hao" trigger a name pronounced "niu niu".
const OTHERS: &str = "行hang 乐yue 长chang 重chong 朝zhao 曾zeng 单shan 还huan 觉jiao 藏zang 弹tan 参shen 都du \
陆liu 大dai 查zha 仇qiu 翟zhai 盛cheng 奇ji 便pian 调tiao 传zhuan 角jue 降xiang 校jiao 茜xi 露lou 模mu 血xie 宿xiu 似shi";

/// What people say all the time, often twice in a row.
const COMMON: &str = "你好 您好 好的 好吧 好啊 可以 没事 没有 没错 不是 不行 不用 不要 不对 不知道 知道 是的 对的 对啊 \
是啊 行吧 就是 还有 然后 这个 那个 什么 怎么 为什么 哪里 这里 那里 现在 今天 明天 一个 一下 一点 我们 你们 他们 \
谢谢 抱歉 对不起 没关系 再见 拜拜 晚安 早安 早上好 晚上好 哈喽 等等 等一下 停一下 快点 慢点 过来 来了 走了 \
加油 干杯 恭喜 天哪 爸爸 妈妈 爷爷 奶奶 哥哥 姐姐 弟弟 妹妹 宝宝 宝贝 老师 老板 老公 老婆 师傅 朋友 \
哈哈 呵呵 嘿嘿 嗯嗯 \
hello okay yeah yes please thanks thank you sorry right really well wait what where when why there here this \
that then okay okey good great fine sure never maybe come stop goodbye byebye good morning good night \
mama papa mommy daddy honey baby guys";

/// Why he cannot have this name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unfit {
    /// It has something that is neither Chinese nor English.
    Letters,
    Short,
    Long,
    /// People say it without calling him.
    Common,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name {
    text: String,
    /// One for each way to read it.
    sounds: Vec<Vec<u8>>,
    /// It has nothing but Chinese characters.
    chinese: bool,
    /// He has had this one before others were possible, and nothing may wake him more often since then.
    usual: bool,
}

impl Default for Name {
    fn default() -> Self {
        Self::of(USUAL)
    }
}

impl Name {
    /// The name that the user has typed, if it can wake him and little else does.
    pub fn new(text: &str) -> Result<Self, Unfit> {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let known = |c: char| c.is_ascii_alphabetic() || matches!(c, ' ' | '\'' | '-' | '.');
        let known = |c: char| known(c) || c.to_pinyin().is_some();
        if !text.chars().all(known) {
            return Err(Unfit::Letters);
        }
        let name = Self::of(&text);
        let syllables = text.chars().filter(|c| !c.is_ascii()).count();
        let short = |sound: &Vec<u8>| sound.iter().map(|it| alone(*it)).sum::<f32>() < SHORTEST;
        if syllables == 1 && text.chars().count() == 1 || name.sounds.iter().all(short) {
            return Err(Unfit::Short);
        }
        if name.sounds.iter().all(|sound| sound.len() > LONGEST) {
            return Err(Unfit::Long);
        }
        if COMMON
            .split_whitespace()
            .any(|word| name.strip(word) == Some(""))
        {
            return Err(Unfit::Common);
        }
        Ok(name)
    }

    fn of(text: &str) -> Self {
        let mut sounds = vec![Vec::new()];
        let mut chinese = true;
        for unit in units(text) {
            chinese &= unit.chinese;
            sounds = sounds
                .iter()
                .flat_map(|begun| {
                    unit.sounds
                        .iter()
                        .map(move |next| [&begun[..], next].concat())
                })
                .take(READINGS)
                .collect();
        }
        Self {
            text: text.into(),
            sounds,
            chinese,
            usual: text == USUAL,
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// How often `text` calls him at its start, and what follows.
    pub fn calls<'a>(&self, text: &'a str) -> (usize, &'a str) {
        let (mut count, mut rest) = (0, skip_marks(text));
        loop {
            // The name may itself begin like a greeting.
            if let Some(after) = self.strip(rest) {
                rest = skip_marks(after);
                count += 1;
            } else if let Some(after) = strip_greeting(rest, count > 0) {
                rest = after;
            } else {
                return (count, rest);
            }
        }
    }

    /// What follows the name if `text` starts with something that sounds like it.
    pub fn strip<'a>(&self, text: &'a str) -> Option<&'a str> {
        let ends = self.sounds.iter().filter_map(|sound| {
            let mut best = None;
            let mut row = Row::new(sound);
            let mut chinese = true;
            for (count, unit) in (1..).zip(units(text)) {
                chinese &= unit.chinese;
                row.add(&unit.sounds);
                let cost = row.cost(sound.len());
                let near = cost <= self.limit(chinese, sound.len());
                // Chinese names must have the same syllable count, one syllable per character.
                let fits = !(chinese && self.chinese) || count == self.text.chars().count();
                if near && fits && best.is_none_or(|(least, _)| cost < least) {
                    best = Some((cost, unit.end));
                }
                if row.length > sound.len() * 2 {
                    break;
                }
            }
            best
        });
        let (_, end) = ends.min_by(|a, b| a.0.total_cmp(&b.0))?;
        Some(&text[end..])
    }

    /// What comes before the name if `text` ends with something that sounds like it.
    pub fn strip_end<'a>(&self, text: &'a str) -> Option<&'a str> {
        let starts: Vec<_> = units(text).skip(1).map(|unit| unit.start).collect();
        let is_name = |start: &usize| self.strip(&text[*start..]).is_some_and(str::is_empty);
        let start = starts.into_iter().rev().find(is_name)?;
        Some(&text[..start])
    }

    /// How different so many letters may be. `chinese` says that what was heard is all in characters.
    fn limit(&self, chinese: bool, letters: usize) -> f32 {
        let short = self.chinese && self.text.chars().count() < 3;
        let limit = if self.usual || chinese && short {
            0.0
        } else if chinese {
            CHINESE_LIMIT
        } else {
            LIMIT
        };
        limit * letters as f32
    }

    /// Whether `text` is the beginning of the name and nothing else.
    pub fn begins_with(&self, text: &str) -> bool {
        self.sounds.iter().any(|sound| {
            let mut row = Row::new(sound);
            let mut chinese = true;
            for unit in units(text) {
                chinese &= unit.chinese;
                row.add(&unit.sounds);
            }
            let cost = (0..=sound.len())
                .map(|at| row.cost(at))
                .fold(f32::MAX, f32::min);
            cost <= self.limit(chinese, row.length)
        })
    }

    /// Allow a looser match for a short name before a stop request during speech.
    /// Wake-up detection uses the stricter match.
    pub fn resembles(&self, text: &str) -> bool {
        let text = skip_marks(text);
        if text.is_empty() {
            return false;
        }
        let parts: Vec<_> = units(text).collect();
        if parts.is_empty() {
            return false;
        }
        let chinese = parts.iter().all(|u| u.chinese);
        if chinese && self.chinese && parts.len() != self.text.chars().count() {
            return false;
        }
        self.sounds.iter().any(|sound| {
            let mut row = Row::new(sound);
            for unit in &parts {
                row.add(&unit.sounds);
            }
            row.cost(sound.len()) <= 0.5 * sound.len() as f32
        })
    }
}

/// How sure it is that somebody is meant by a name that nobody has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Meant {
    Surely,
    Perhaps,
}

/// Return the closest phonetic match for `said` among `names` only if it is unique.
pub fn nearest<'a>(said: &str, names: impl Iterator<Item = &'a str>) -> Option<(&'a str, Meant)> {
    /// One letter of three may be another, as in da for dai.
    const SURE: f32 = 0.34;
    /// Beyond this, somebody else is meant who is not there.
    const FARTHEST: f32 = 0.67;
    let mut best: Option<(&str, f32)> = None;
    let mut several = false;
    for name in names {
        let cost = distance(said, name);
        match best {
            Some((_, least)) if cost > least => {}
            Some((_, least)) if cost == least => several = true,
            _ => (best, several) = (Some((name, cost)), false),
        }
    }
    let (name, cost) = best.filter(|(_, cost)| !several && *cost <= FARTHEST)?;
    let meant = if cost <= SURE {
        Meant::Surely
    } else {
        Meant::Perhaps
    };
    Some((name, meant))
}

/// 0 if both sound the same, 1 or more if they have nothing in common.
fn distance(said: &str, name: &str) -> f32 {
    let between = |heard: &[Vec<u8>], sounds: &[Vec<u8>]| {
        let one = |sound: &Vec<u8>| {
            let mut row = Row::new(sound);
            row.add(heard);
            row.cost(sound.len()) / row.length.max(sound.len()).max(1) as f32
        };
        sounds.iter().map(one).fold(f32::MAX, f32::min)
    };
    let (heard, meant): (Vec<_>, Vec<_>) = (units(said).collect(), units(name).collect());
    if heard.iter().chain(&meant).all(|unit| unit.chinese) {
        if heard.len() != meant.len() {
            return f32::MAX;
        }
        // Similar pronunciations must not make number ten match number four.
        let number = |c: &char| "一二三四五六七八九十".contains(*c) || c.is_ascii_digit();
        if !said.chars().filter(number).eq(name.chars().filter(number)) {
            return f32::MAX;
        }
        // Use the largest syllable difference so a shared suffix cannot hide a mismatch.
        let pairs = heard.iter().zip(&meant);
        return pairs
            .map(|(heard, meant)| between(&heard.sounds, &meant.sounds))
            .fold(0.0, f32::max);
    }
    between(&Name::of(said).sounds, &Name::of(name).sounds)
}

fn skip_marks(text: &str) -> &str {
    text.trim_start_matches(|c: char| !c.is_alphanumeric())
}

/// Without the greeting at the start. Between two calls, only what still belongs to them.
fn strip_greeting(text: &str, called: bool) -> Option<&str> {
    const GREETINGS: [&str; 10] = [
        "哈喽", "你好", "嘿", "嗨", "哎", "诶", "欸", "喂", "hey", "hi",
    ];
    // As in Lucy and Lucy, which is how the recognizer writes a short pause.
    let words: &[&str] = if called { &["and"] } else { &GREETINGS };
    words.iter().find_map(|word| {
        let start = text.get(..word.len())?;
        let rest = &text[word.len()..];
        let whole = !word.is_ascii() || !rest.starts_with(|c: char| c.is_ascii_alphabetic());
        (whole && start.eq_ignore_ascii_case(word)).then(|| skip_marks(rest))
    })
}

/// The least that it costs to turn what was heard so far into the first letters of the name, for each
/// number of them.
struct Row<'a> {
    sound: &'a [u8],
    costs: Vec<f32>,
    length: usize,
}

impl<'a> Row<'a> {
    fn new(sound: &'a [u8]) -> Self {
        let costs = iter::once(0.0).chain(sound.iter().scan(0.0, |sum, letter| {
            *sum += alone(*letter);
            Some(*sum)
        }));
        Self {
            sound,
            costs: costs.collect(),
            length: 0,
        }
    }

    fn cost(&self, letters: usize) -> f32 {
        self.costs[letters]
    }

    /// Add the letters of one more character or word, with the reading that fits best.
    fn add(&mut self, readings: &[Vec<u8>]) {
        let after = |reading: &Vec<u8>| {
            let mut costs = self.costs.clone();
            for heard in reading {
                let mut before = costs[0];
                costs[0] += alone(*heard);
                for (at, letter) in self.sound.iter().enumerate() {
                    let replaced = before + instead(*heard, *letter);
                    before = costs[at + 1];
                    let added = before + alone(*heard);
                    costs[at + 1] = replaced.min(added).min(costs[at] + alone(*letter));
                }
            }
            costs
        };
        let all = readings.iter().map(after);
        let best = all.reduce(|a, b| a.iter().zip(&b).map(|(a, b)| a.min(*b)).collect());
        self.length += readings.first().map_or(0, Vec::len);
        if let Some(best) = best {
            self.costs = best;
        }
    }
}

/// What it costs to miss this letter or to hear it for nothing.
fn alone(letter: u8) -> f32 {
    if is_vowel(letter) { 1.0 } else { 2.0 }
}

fn instead(heard: u8, letter: u8) -> f32 {
    // Allow similar consonants across languages, as in the pinyin "Lu Xi" for "Lucy".
    const TWINS: [&[u8]; 3] = [b"sx", b"cq", b"jz"];
    const ALIKE: [&[u8]; 9] = [
        b"scjzxq", b"nm", b"nl", b"lr", b"hf", b"bp", b"dt", b"gkc", b"gj",
    ];
    let both = |set: &&[u8]| set.contains(&heard) && set.contains(&letter);
    if heard == letter {
        0.0
    } else if TWINS.iter().any(both) {
        0.1
    } else if is_vowel(heard) && (is_vowel(letter) || letter == b'r')
        || is_vowel(letter) && heard == b'r'
        || ALIKE.iter().any(both)
    {
        1.0
    } else {
        2.0
    }
}

fn is_vowel(letter: u8) -> bool {
    b"aeiou".contains(&letter)
}

/// One Chinese character or digit, or one other word.
struct Unit {
    start: usize,
    end: usize,
    chinese: bool,
    sounds: Vec<Vec<u8>>,
}

fn units(text: &str) -> impl Iterator<Item = Unit> {
    let mut chars = text.char_indices().peekable();
    iter::from_fn(move || {
        let (start, first) = chars.find(|(_, c)| c.is_alphanumeric())?;
        let mut end = start + first.len_utf8();
        if !first.is_ascii_alphabetic() {
            return Some(Unit {
                start,
                end,
                chinese: true,
                sounds: readings(first),
            });
        }
        while let Some((at, c)) = chars.next_if(|(_, c)| c.is_ascii_alphabetic() || *c == '\'') {
            end = at + c.len_utf8();
        }
        Some(Unit {
            start,
            end,
            chinese: false,
            sounds: vec![letters(&text[start..end])],
        })
    })
}

fn readings(c: char) -> Vec<Vec<u8>> {
    // The recognizer writes numbers as digits.
    let c = c.to_digit(10).map_or(c, |digit| {
        ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九'][digit as usize]
    });
    let usual = c.to_pinyin().map(Pinyin::plain);
    let others = OTHERS.split_whitespace();
    let all = usual
        .into_iter()
        .chain(others.filter_map(|it| it.strip_prefix(c)));
    let mut all: Vec<_> = all.map(syllable).collect();
    if all.is_empty() {
        all.push(vec![b'?']);
    }
    all
}

/// The sounds of a syllable in pinyin. The dialects mix up most of what becomes the same here.
fn syllable(pinyin: &str) -> Vec<u8> {
    replaced(
        pinyin.into(),
        &[
            ("ü", "u"),
            ("ng", "n"),
            ("ou", "o"),
            ("zh", "z"),
            ("ch", "c"),
            ("sh", "s"),
            ("yi", "i"),
            ("yu", "u"),
            ("y", "i"),
            ("wu", "u"),
            ("w", "v"),
        ],
    )
}

/// The sounds of an English word, or of pinyin that the recognizer has written. This is rough, and good
/// enough to compare them.
fn letters(word: &str) -> Vec<u8> {
    let mut word = word.to_lowercase().replace('\'', "").into_bytes();
    word.dedup();
    let mut word = String::from_utf8(word).unwrap_or_default();
    if let Some(rest) = word.strip_prefix('x') {
        word = format!("X{rest}");
    }
    let rules = [
        ("ng", "n"),
        ("sh", "s"),
        ("zh", "Z"),
        ("tch", "c"),
        ("ch", "C"),
        ("ph", "f"),
        ("th", "s"),
        ("ck", "k"),
        ("qu", "ku"),
        ("ce", "se"),
        ("ci", "si"),
        ("cy", "si"),
        ("ca", "ka"),
        ("co", "ko"),
        ("cu", "ku"),
        ("cl", "kl"),
        ("cr", "kr"),
        ("ge", "je"),
        ("gi", "ji"),
        ("x", "ks"),
        ("C", "c"),
        ("z", "s"),
        ("Z", "z"),
        ("X", "x"),
        ("yu", "u"),
        ("y", "i"),
        ("w", "v"),
    ];
    let mut letters = replaced(word, &rules);
    // Many people do not say the r in Jarvis, and the recognizer often leaves it out.
    let silent = |at: usize| {
        at > 0 && is_vowel(letters[at - 1]) && letters.get(at + 1).is_none_or(|it| !is_vowel(*it))
    };
    let keep: Vec<_> = (0..letters.len())
        .map(|at| letters[at] != b'r' || !silent(at))
        .collect();
    let mut keep = keep.into_iter();
    letters.retain(|_| keep.next().unwrap_or(true));
    letters
}

/// Without double letters, too.
fn replaced(word: String, rules: &[(&str, &str)]) -> Vec<u8> {
    let word = rules
        .iter()
        .fold(word, |word, (from, to)| word.replace(from, to));
    let mut letters = word.into_bytes();
    letters.dedup();
    letters
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn calls(name: &str, text: &str, count: usize, rest: &str) {
        let name = Name::new(name).unwrap();
        assert_eq!(name.calls(text), (count, rest), "{text}");
    }

    #[test]
    fn finds_whom_the_user_means() {
        let there = ["阿呆", "阿瓜", "Claude Code", "一号", "四号"];
        let near = |said| nearest(said, there.into_iter());
        for (said, meant) in [
            ("阿大", "阿呆"),
            ("阿戴", "阿呆"),
            ("阿刮", "阿瓜"),
            ("Cloud Code", "Claude Code"),
        ] {
            assert_eq!(near(said), Some((meant, Meant::Surely)), "{said}");
        }
        assert_eq!(near("阿花"), Some(("阿瓜", Meant::Perhaps)));
        for other in ["马里奥", "三号", "二号", "十号", "呆", "Codex", ""] {
            assert_eq!(near(other), None, "{other}");
        }
        assert_eq!(nearest("阿大", ["阿呆", "阿代"].into_iter()), None);
    }

    #[test]
    fn a_name_is_known_by_its_sound() {
        calls("老六", "老刘，老6，几点了", 2, "几点了");
        calls("小明", "小名小鸣。", 2, "");
        calls("旺财", "Wang Cai 旺才", 2, "");
        calls(
            "Lucy",
            "露西，Lucy. What time is it?",
            2,
            "What time is it?",
        );
        calls("Jarvis", "Javis, Jarvis", 2, "");
        calls("Lucy", "Lucy and Lucy", 2, "");
        calls("嗨皮", "嗨皮嗨皮", 2, "");
        calls("小明", "小花小花", 0, "小花小花");
        calls("Friday", "Sunday, Sunday", 0, "Sunday, Sunday");
    }

    /// Said twice, these must not wake him.
    #[track_caller]
    fn sleeps_on(name: &str, words: &str) {
        let him = Name::new(name).unwrap();
        for word in words.split(' ') {
            let text = format!("{word}，{word}");
            assert!(him.calls(&text).0 < 2, "{word} wakes {name}");
        }
    }

    #[test]
    fn words_that_only_resemble_the_name_do_not_wake_him() {
        sleeps_on(
            "老六",
            "老李 老了 老牛 老罗 老吕 老卢 老鲁 老路 老黎 老楼 老累 老乐 来了 老舅",
        );
        let him = Name::default();
        for text in [
            "老六老了以后怎么办",
            "老六老李都来了",
            "老六啊老六，你可真行",
        ] {
            assert!(him.calls(text).0 < 2, "{text}");
        }
        for text in ["leo liu, leo liu", "lao liar, lao liar"] {
            assert!(him.calls(text).0 < 2, "{text}");
        }
        assert_eq!(him.calls("Lao Liu, lao liu").0, 2);
        // All that woke him before he could have another name.
        for first in "老牢佬劳捞姥".chars() {
            for second in "六6刘留流溜柳陆".chars() {
                let text = format!("{first}{second}{first}{second}");
                assert_eq!(him.calls(&text).0, 2, "{text}");
            }
        }
        sleeps_on("小明", "小心 说明 要命 下面 小声");
        sleeps_on("小智", "消息 笑死 小姐 小事 小鸡");
        sleeps_on("小西", "小事 小时");
        sleeps_on("大黄", "能行 他还");
        sleeps_on("豆包", "豆腐");
        sleeps_on("汤圆", "三元");
        sleeps_on("旺财", "忘了");
        sleeps_on("Lucy", "老师 路上 没事");
        sleeps_on("小月亮", "小太阳 笑脸 有两样");
        calls("小月亮", "叫月亮，小月亮", 2, "");
    }

    #[test]
    fn only_the_usual_readings_count() {
        for (name, text) in [
            ("行行", "星星星星"),
            ("潘潘", "攀攀，攀攀"),
            ("平平", "萍萍萍萍"),
            ("乐乐", "月月月月"),
            ("派派", "派派派派"),
        ] {
            assert_eq!(Name::new(name).unwrap().calls(text).0, 2, "{name}");
        }
        sleeps_on("妞妞", "好好");
    }

    #[test]
    fn a_name_that_common_words_would_call_is_refused() {
        for name in [
            "妈咪", "好哒", "Mimi", "哈利", "Buddy", "Lucy", "李浩", "知了",
        ] {
            let Ok(him) = Name::new(name) else { continue };
            let word = COMMON
                .split_whitespace()
                .find(|word| him.calls(&format!("{word}, {word}")).0 >= 2);
            assert_eq!(word, None, "{name}");
        }
    }

    #[test]
    fn a_name_can_stand_at_the_end() {
        let name = Name::new("Friday").unwrap();
        assert_eq!(name.strip_end("stop, Friday"), Some("stop, "));
        assert_eq!(name.strip_end("stop it"), None);
    }

    #[test]
    fn names_that_would_not_work_are_refused() {
        let why = |text| Name::new(text).unwrap_err();
        for text in ["R2D2", "小明！", "Zoë", "アイ"] {
            assert_eq!(why(text), Unfit::Letters, "{text}");
        }
        for text in ["", "  ", "庄", "Bo", "阿福", "阿花", "丫丫"] {
            assert_eq!(why(text), Unfit::Short, "{text}");
        }
        assert_eq!(why("诸葛亮司马懿关羽张飞"), Unfit::Long);
        for text in ["你好", "妈妈", "Thanks", "再见"] {
            assert_eq!(why(text), Unfit::Common, "{text}");
        }
        assert_eq!(Name::new("  Mr  Black ").unwrap().text(), "Mr Black");
        // A rare pronunciation of the surname Wang would fall below the length threshold.
        assert!(Name::new("老王").is_ok());
    }
}
