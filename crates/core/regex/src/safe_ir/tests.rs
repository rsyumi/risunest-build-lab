use super::Replaced;
use crate::engine::{tests::budget, CompiledPattern, MatchLimits, DEFAULT_MATCH_LIMITS};
use risunest_ir::stage::StageError;
use risunest_ir::Text;

fn units(value: &str) -> Vec<u16> { value.encode_utf16().collect() }

fn compile(pattern: &str, flags: &str) -> CompiledPattern { CompiledPattern::compile(&units(pattern), flags).unwrap_or_else(|error| panic!("/{pattern}/{flags}: {error:?}")) }

/// What the plan makes of `input`, `None` when it leaves it to the general engine.
fn planned(compiled: &CompiledPattern, input: &str, template: &str) -> Option<String> {
    let budget = budget();
    match compiled.replace_text(&Text::from_str(input, &budget).unwrap(), &units(template), DEFAULT_MATCH_LIMITS, &budget).unwrap() {
        Replaced::Same => Some(input.into()),
        Replaced::New(text) => Some(text.as_unicode().unwrap().into()),
        Replaced::Declined => None,
    }
}

/// The results are those of `String.prototype.replace` in V8.
#[test]
fn a_plan_gives_what_javascript_gives() {
    for (pattern, flags, input, template, expected) in [
        ("ab|c", "g", "abcab", "<$&>", "<ab><c><ab>"), ("(a)(b|d)c", "g", "adcabc", "$2$1", "daba"), ("[a-c]{1,3}x", "gu", "abx cx", "$&$&", "abxabx cxcx"),
        ("(?:ab){2}", "g", "ababab", "-", "-ab"), ("\\.", "u", "a.b.", "$'", "ab.b."),
        // Repeats, and what of them can be empty.
        ("a*", "g", "baac", "-", "-b--c-"), ("a*?", "g", "aa", "-", "-a-a-"), ("", "gu", "😀a", "-", "-😀-a-"), ("a|", "g", "aab", "-", "---b-"),
        ("(?:a|b*)*c", "g", "abbac c", "-", "- -"), ("(?:a?)*?b", "g", "aab", "-", "-"), ("(a)+", "g", "aab", "[$1]", "[a]b"),
        ("(?:(a)|b)+", "g", "ab", "[$&]", "[ab]"),
        // Alternatives that begin alike.
        ("a{1,2}[ab]|a{1,2}c", "g", "aac", "-", "-c"), (".*a|.*b", "g", "ab", "-", "--"), ("(?:[^]*?</a>|[^]*?</b>)y", "g", "x</b>y</a>y", "-", "-"),
        ("(?:a|ab)c|(?:a|ab)b", "g", "abc", "-", "-"),
        // Classes.
        (".", "g", "a\r\n\u{2028}\u{2029}\u{85}", "-", "-\r\n\u{2028}\u{2029}-"),
        ("\\s", "g", " \u{a0}\u{3000}\u{feff}\u{85}\u{180e}\u{200b}\t", "-", "----\u{85}\u{180e}\u{200b}-"),
        ("\\S+", "g", "a\u{feff}b\u{85}", "-", "-\u{feff}-"), ("\\w+", "g", "aé_1가", "-", "-é-가"), ("\\W+", "g", "aé_1가", "-", "a-_1-"),
        ("\\d", "g", "1١", "-", "-١"), ("[\\s\\S]*", "", "a\nb", "-", "-"), ("[^]", "g", "a\n", "-", "--"), ("[]|a", "g", "ab", "-", "-b"),
        ("[a-\\d]", "g", "a-1b", "_", "___b"), ("[\\b]", "g", "a\u{8}b", "_", "a_b"), ("[^\\S\\n]+", "g", "a \t\nb", "_", "a_\nb"),
        ("{{(\\w+)}}", "g", "{{user}} {", "<$1>", "<user> {"), ("a{,2}", "g", "aa{,2}", "-", "a-"), ("\\u{61}", "gu", "a", "-", "-"),
        ("\\0\\x41\\u0042", "g", "\u{0}AB", "-", "-"),
        // Anchors, names, `m` and `s`.
        ("\\b", "g", "ab 가 c", "|", "|ab| 가 |c|"), ("(?<x>a)(?<y>b)?", "g", "aab", "$<y>$<x>$<z>$2", "abab"),
        ("(a)", "g", "a", "$<x>$1$2$01$10", "$<x>a$2aa0"), ("(?<x>a)|(?<x>b)", "g", "ab", "[$<x>]", "[a][b]"), ("a$", "g", "a\n", "-", "a\n"),
        ("^a", "g", "aa", "-", "-a"), ("^.*$", "gm", "a\nb", "<$&>", "<a>\n<b>"), ("^", "g", "a\rb", "-", "-a\rb"),
        ("^\\s*", "gm", "\n a", "-", "-a"), (".", "gs", "a\r\n\u{2028}", "-", "----"), ("\\b", "g", "é1", "|", "é|1|"),
        ("\\B", "g", "가나", "|", "|가|나|"),
        // Characters beyond U+FFFF, which are two units without `u`.
        (".", "gu", "a😀", "-", "--"), (".+", "g", "a😀", "-", "-"), (".*", "g", "a😀", "-", "--"), (".*?b", "g", "😀b", "-", "-"),
        ("^.*$", "gm", "😀\n😀", "<$&>", "<😀>\n<😀>"), ("(.+)b", "g", "😀b", "[$1]", "[😀]"), ("\"(.*?)\"", "g", "\"😀\" \"a\"", "[$1]", "[😀] [a]"),
        ("😀", "g", "a😀", "-", "a-"), ("[😀]", "gu", "😀", "-", "-"), ("\\ud83d\\ude00", "g", "😀", "-", "-"), ("\\ud83d\\ude00", "gu", "😀", "-", "-"),
        ("\\W+a", "g", "😀a", "-", "-"), ("(?:.|\\n)*?b", "g", "😀\nb", "-", "-"), ("\\S*a|b", "g", "😀b", "-", "😀-"),
        // Letters of both cases.
        ("kſa|\\B", "gi", "Kſa", "|", "|"), ("[^\\s\\S]", "giu", "\u{d7ff}\u{e000}", "-", "\u{d7ff}\u{e000}"), ("s", "gi", "sSſ", "-", "--ſ"),
        ("k", "gi", "kK\u{212a}", "-", "--\u{212a}"), ("ſ", "gi", "sSſ", "-", "sS-"), ("\\u212a", "gi", "kK\u{212a}", "-", "kK-"),
        ("i", "gi", "iIİı", "-", "--İı"), ("ı", "gi", "iIİı", "-", "iIİ-"), ("ß", "gi", "ßẞ", "-", "-ẞ"), ("σ", "gi", "σςΣ", "-", "---"),
        ("[ς]", "gi", "σςΣ", "-", "---"), ("é", "gi", "éÉ", "-", "--"), ("ǆ", "gi", "ǆǅǄ", "-", "---"), ("ᾀ", "gi", "ᾀᾈ", "-", "-ᾈ"),
        ("[^k]", "gi", "K\u{212a}a", "-", "K--"), ("[Z-a]", "gi", "AzZa[`", "-", "------"), ("\\w", "gi", "ſk\u{212a}", "-", "ſ-\u{212a}"),
        ("[\\u0400-\\u042f]", "gi", "Жж", "-", "--"), ("é가\\.", "gi", "É가.", "-", "-"), ("\\ud801\\udc00", "gi", "𐐨", "-", "𐐨"),
        ("s", "giu", "sSſ", "-", "---"), ("k", "giu", "kK\u{212a}", "-", "---"), ("[^k]", "giu", "K\u{212a}a", "-", "K\u{212a}-"),
        ("ß", "giu", "ßẞ", "-", "--"), ("σ", "giu", "σςΣ", "-", "---"), ("i", "giu", "iIİı", "-", "--İı"), ("\\w", "giu", "ſ\u{212a}é", "-", "--é"),
        ("\\W", "giu", "ſ\u{212a}é", "-", "ſ\u{212a}-"), ("[^\\W]", "giu", "ſ\u{212a}é", "-", "--é"), ("𐐀", "giu", "𐐨", "-", "-"),
        ("ᾀ", "giu", "ᾀᾈ", "-", "--"), ("[\\s\\S]", "giu", "aſ😀", "-", "---"), ("[^\\s\\S]", "giu", "aſ😀", "-", "aſ😀"),
    ] {
        assert_eq!(planned(&compile(pattern, flags), input, template).as_deref(), Some(expected), "/{pattern}/{flags} on {input:?}");
    }
    // An empty match in the middle of a character of two bytes hides the match around it from the crate's own test.
    let text = Text::from_str("Kſa", &budget()).unwrap();
    assert_eq!(compile("kſa|\\B", "gi").safe_for(&text).unwrap().0.is_match("Kſa"), Some(true));
}

#[test]
fn a_text_that_a_plan_reads_in_another_way_goes_to_the_general_engine() {
    for (pattern, flags, input, template) in [
        // Repeats, and what of them can be empty.
        ("(a*)*", "g", "b", "[$1]"), ("(a*)+", "", "b", "[$1]"), ("(?:(a)|b)+", "g", "ab", "[$1]"), ("(?:(a)|(b))*", "", "abb", "[$1|$2]"),
        ("(?:(a)?b){2}", "g", "abb", "[$1]"),
        // Anchors, names, `m` and `s`.
        ("(?:(?<x>a)|b){2}", "g", "ab", "[$<x>]"), ("^.*$", "gm", "a\r\nb", "<$&>"), ("$", "gm", "a\u{2028}b", "-"),
        // Characters beyond U+FFFF, which are two units without `u`.
        (".", "g", "a😀", "-"), ("a*", "g", "😀", "-"), ("(.)+", "g", "😀", "[$1]"), ("[^\"]{2}", "g", "😀a", "-"), ("[^\"]{2,}", "g", "😀", "-"),
        (".??", "g", "😀", "-"), ("😀+", "g", "😀😀", "-"), ("\\ude00+", "g", "😀", "-"), ("[😀]", "g", "😀", "-"), ("\\ud83d", "g", "😀", "-"), ("\\B", "g", "😀", "|"),
        (".\\B", "g", "😀", "|"), ("a|.", "g", "😀", "-"), ("(\\S)\\S*", "g", "😀", "[$1]"), ("(\\S*)\\S", "g", "😀", "[$1]"), (".+b|.", "g", "😀", "-"),
        ("\\W+\\B", "g", "😀a😀a", "-"), ("\\B[\\s\\S]+", "g", "a😀", "-"), ("\\b.*|", "gi", "-😀aa", "-"),
    ] {
        let compiled = compile(pattern, flags);
        assert!(compiled.has_safe_plan(), "/{pattern}/{flags}");
        assert_eq!(planned(&compiled, input, template), None, "/{pattern}/{flags} on {input:?}");
    }
}

#[test]
fn what_a_plan_cannot_tell_has_none() {
    let deep = format!("{}a{}", "(?:".repeat(40), ")".repeat(40));
    let groups = "(a)".repeat(128);
    let never_run = format!("{groups}{{0}}");
    for (pattern, flags) in [("(?=a)a", "g"), ("(?!b)a", "g"), ("(?<=a)b", "g"), ("(?<!a)b", "g"), ("(a)\\1", "g"), ("\\1(a)", "g"), ("(?<x>a)\\k<x>", "g"), ("a", "gy"),
        ("a", "gv"), ("\\p{L}", "gu"), ("(?i:a)", "g"), ("\\ca", "g"), ("\\07", "g"), ("\\u{2}", "g"), ("(a){0}b", "g"), ("(?:|a)+", "g"), ("(?:a*?)*b", "g"), ("\\b", "giu"),
        ("(?:.{0,1}^\\S*?)+", "g"), ("(?:\\b.??){0,1}", "g"), ("a{1,99999}", "g"), (&deep, "g"), (&groups, "g"), (&never_run, "g")] {
        assert!(!compile(pattern, flags).has_safe_plan(), "/{pattern}/{flags}");
    }
}

#[test]
fn the_size_of_a_search_and_the_time_of_a_replacement_are_bounded() {
    let (budget, text) = (budget(), "a".repeat(40_000));
    assert_eq!(planned(&compile("a{1,1500}b?$", "g"), &text, "-"), None);
    assert_eq!(planned(&compile("a{1,80}b?$", "g"), &text, "-").map(|text| text.len()), Some(39_921));
    // The clock is read between the matches, so a text without a match is searched whatever the time.
    let limits = MatchLimits { time: std::time::Duration::ZERO, ..DEFAULT_MATCH_LIMITS };
    let replace = |input: &str| compile("a", "g").replace_text(&Text::from_str(input, &budget).unwrap(), &[], limits, &budget);
    assert!(matches!(replace("b"), Ok(Replaced::Same)));
    assert_eq!(replace("aa").err(), Some(StageError::Limit("regex-deadline".into())));
}

#[test]
fn a_replacement_that_the_general_engine_does_faster_is_left_to_it() {
    let field = |k: usize, value: &str, end: &str| format!("<f{k}>{value}</f{k}>{end}");
    for (fields, plan) in [(15, true), (17, false)] {
        let pattern: String = (0..fields).map(|k| field(k, "([\\s\\S]*?)", "\\s*")).collect();
        let panel: String = (0..fields).map(|k| field(k, "값", "\n")).collect();
        assert_eq!(planned(&compile(&pattern, "g"), &format!("a{panel}b"), "$2").as_deref(), plan.then_some("a값b"));
        // A search that would not end there still ends by the plan.
        let stuck = compile(&format!("{pattern}(?:a+)+b"), "g").exec(&units(&format!("{panel}{}", "a".repeat(60))), 0, DEFAULT_MATCH_LIMITS, &budget());
        assert_eq!(stuck, Ok(None));
    }
    assert_eq!(planned(&compile("[^]{400}", "g"), "ab", "-").as_deref(), Some("ab"));
    assert_eq!(planned(&compile("[^]{800}", "g"), "ab", "-"), None);
    let limits = MatchLimits { work_units: 500_000, ..DEFAULT_MATCH_LIMITS };
    let short = units(&"a".repeat(1_400));
    assert_eq!(compile("[^]{1500}", "g").exec(&short, 0, limits, &budget()), Err(StageError::Limit("regex-work".into())));
    assert_eq!(compile("(?:a+)+b", "g").exec(&short, 0, limits, &budget()), Ok(None));
    // Groups are read once more, which a long match has no gain from.
    let long = format!("<a>{}</a>", "b".repeat(80_000));
    assert_eq!(planned(&compile("<a>([^]*)</a>", "g"), &long, "-").as_deref(), Some("-"));
    assert_eq!(planned(&compile("<a>([^]*)</a>", "g"), &long, "$1"), None);
}

#[test]
fn a_plan_takes_over_a_search_that_backtracks_for_long() {
    let budget = budget();
    let exec = |pattern: &str, input: &str, last_index: usize, limits: MatchLimits| compile(pattern, "g").exec(&units(input), last_index, limits, &budget);
    let stuck = format!("😀{}!", "a".repeat(60));
    assert_eq!(exec("(a+)+$", &stuck, 0, DEFAULT_MATCH_LIMITS), Ok(None));
    assert_eq!(exec("(a+)+b", &format!("{stuck}가aab"), 2, DEFAULT_MATCH_LIMITS), Ok(Some(vec![Some(64..67), Some(64..66)])));
    let long = format!("{}c", "a".repeat(100_000));
    assert_eq!(exec("(?:a+)+b|(a+)+c", &format!("-{long}"), 0, DEFAULT_MATCH_LIMITS), Ok(Some(vec![Some(1..100_002), Some(1..100_001)])));
    // The groups count in how long that takes.
    let text = Text::from_str(&long, &budget).unwrap();
    assert!(compile("(a+)c", "g").safe_for(&text).unwrap().0.find_from(&long, 0).is_some());
    assert!(compile(&format!("{}(a+)c", "()".repeat(60)), "g").safe_for(&text).unwrap().0.find_from(&long, 0).is_none());
    // A limit below the steps that the general engine gets first is still one.
    let limits = MatchLimits { work_units: 10_000, ..DEFAULT_MATCH_LIMITS };
    assert_eq!(exec("(a+)+$", &stuck, 0, limits), Err(StageError::Limit("regex-work".into())));
}

/// xorshift64.
struct Rng(u64);
impl Rng {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % bound as u64) as usize
    }
    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str { items[self.below(items.len())] }
}

const LITERALS: &[&str] = &["a", "b", "ab", "A", "k", "S", "ſ", "\u{212a}", "é", "É", "ß", "ς", "Σ", "İ", "가", "あ", "。", "😀", "-", " ", "\\n", "\\.", "\\u3131",
    "1", "_", "{", "}"];
const CLASSES: &[&str] = &["[ab]", "[^a]", "[^a-c\\n]", ".", ".", "\\s", "\\S", "\\d", "\\D", "\\w", "\\W", "[\\s\\S]", "[^]", "[가-힣]", "[^\\s가]", "[a-z]", "[A-Zé]",
    "[^ſ-ž]", "[\\w-]", "[ς😀]", "[^\\W_]", "[\\ud800-\\udbff]"];
const LOOKS: &[&str] = &["^", "$", "\\b", "\\B"];
const QUANTIFIERS: &[&str] = &["*", "+", "?", "*?", "+?", "??", "{2}", "{1,2}", "{0,2}?", "{1,}", "{2,}?"];
const INPUT: &[&str] = &["a", "a", "b", "ab", "A", "k", "K", "s", "S", "ſ", "\u{212a}", "é", "É", "ß", "ς", "σ", "Σ", "İ", "ı", "가", "あ", "。", "😀", "😀", "😃", "-", " ",
    "\n", "\n", ".", "\u{3131}", "1", "_", "\u{feff}", "\u{85}", "\u{180e}", "{", "}"];
const OTHER_LINE_ENDS: &[&str] = &["\r", "\r\n", "\u{2028}", "\u{2029}"];
const TEMPLATES: &[&str] = &["<$&>", "[$1|$2]", "$`|$'", "$<n>$$", "", "あ$2"];

fn disjunction(rng: &mut Rng, depth: usize, named: &mut bool, output: &mut String) {
    // How the first alternative begins, and some of the others as well.
    let mut start = String::new();
    for index in 0..1 + rng.below(8) / 5 {
        if index > 0 {
            output.push('|');
            if rng.below(3) == 0 { output.push_str(&start); }
        }
        let from = output.len();
        for count in 0..rng.below(4).max(rng.below(2)) {
            term(rng, depth, named, output);
            if index + count == 0 { start = output[from..].into(); }
        }
    }
}

fn term(rng: &mut Rng, depth: usize, named: &mut bool, output: &mut String) {
    match rng.below(if depth < 3 { 10 } else { 7 }) {
        0..=2 => output.push_str(rng.pick(LITERALS)),
        3..=5 => output.push_str(rng.pick(CLASSES)),
        6 => return output.push_str(rng.pick(LOOKS)),
        choice => {
            output.push_str(if choice == 9 && !std::mem::replace(named, true) { "(?<n>" } else if choice >= 8 { "(" } else { "(?:" });
            disjunction(rng, depth + 1, named, output);
            output.push(')');
        }
    }
    if rng.below(3) == 0 { output.push_str(rng.pick(QUANTIFIERS)); }
}

#[test]
fn a_plan_agrees_with_the_general_engine_on_random_patterns() {
    let budget = budget();
    let limits = MatchLimits { work_units: 1 << 20, ..DEFAULT_MATCH_LIMITS };
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut planned_patterns, mut compared, mut with_pairs) = (0, 0, 0);
    let mut mismatches = Vec::new();
    for _ in 0..2_400 {
        let mut pattern = String::new();
        disjunction(&mut rng, 0, &mut false, &mut pattern);
        let flags = rng.pick(&["g", "g", "", "gi", "gm", "gs", "gu", "giu", "gimsu", "gims"]);
        let Ok(compiled) = CompiledPattern::compile(&units(&pattern), flags) else { continue };
        if !compiled.has_safe_plan() { continue; }
        planned_patterns += 1;
        let general = compile(&pattern, flags).without_plan();
        let template = units(rng.pick(TEMPLATES));
        for _ in 0..6 {
            let mut input: String = (0..rng.below(9)).map(|_| rng.pick(INPUT)).collect();
            if rng.below(6) == 0 { input.push_str(rng.pick(OTHER_LINE_ENDS)); input.push_str(rng.pick(INPUT)); }
            let (text, data) = (Text::from_str(&input, &budget).unwrap(), units(&input));
            let Ok(expected) = general.replace(&data, &template, limits, &budget) else { continue };
            let (plan, view) = compiled.safe_for(&text).unwrap();
            let mut differs = |what: &str, found: String, expected: String| if found != expected {
                mismatches.push(format!("/{pattern}/{flags} {what} on {input:?}: {found} instead of {expected}"));
            };
            match compiled.replace_text(&text, &template, limits, &budget).unwrap() {
                Replaced::Declined => {}
                replaced => {
                    compared += 1;
                    with_pairs += usize::from(input.contains(['😀', '😃']));
                    let found = match replaced { Replaced::New(text) => text.units().collect(), _ => data.clone() };
                    differs("replace", String::from_utf16_lossy(&found), String::from_utf16_lossy(&expected));
                }
            }
            if let Some(found) = plan.is_match(view) { differs("test", found.to_string(), general.test(&data, limits, &budget).unwrap().to_string()); }
            // A search that starts inside the text, at a character.
            let Some(start) = (1..=data.len()).rev().step_by(3).find(|start| view.is_char_boundary(*start)).filter(|_| flags.contains('g')) else { continue };
            let last_index = view[..start].encode_utf16().count();
            let Ok(expected) = general.exec(&data, last_index, limits, &budget) else { continue };
            if let Ok(Some(found)) = CompiledPattern::search_plan(plan, &data, last_index, &budget) { differs("exec", format!("{found:?}"), format!("{expected:?}")); }
        }
    }
    assert!(mismatches.is_empty(), "{} mismatches of {compared}:\n{}", mismatches.len(), mismatches[..mismatches.len().min(20)].join("\n"));
    assert!(planned_patterns > 1000 && compared > 5000 && with_pairs > 500, "{planned_patterns} {compared} {with_pairs}");
}
