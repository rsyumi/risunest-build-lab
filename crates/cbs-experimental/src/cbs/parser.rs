/// Whether `risuChatParser` can change `s`: `/\{[{#]|<(?:user|char|bot)>/i`.
pub fn has_cbs_syntax(s: &[u16]) -> bool {
    (0..s.len()).any(|i| match s[i] {
        123 => matches!(s.get(i + 1), Some(123 | 35)),
        60 => ["user", "char", "bot"].iter().any(|word| {
            let end = i + 1 + word.len();
            s.get(end) == Some(&62) && s[i + 1..end].iter().zip(word.bytes()).all(|(&c, w)| c | 32 == u16::from(w))
        }),
        _ => false,
    })
}
