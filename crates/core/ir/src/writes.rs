//! The writes a run holds until its owner takes them. A later write of a variable, a field or a message's text replaces
//! the pending one, so a loop that writes the same thing over and over holds one copy of it.

use crate::stage::{Effect, MessageEdit};
use std::collections::HashMap;
use std::hash::Hash;
use std::ops::Deref;

#[derive(Debug, PartialEq, Eq, Hash)]
enum Name { Variable(Vec<u16>), Chat(Vec<u16>), Character(Vec<u16>), Persona }

impl Name {
    fn of(effect: &Effect) -> Option<Self> {
        Some(match effect {
            Effect::ChatVariable { name, .. } => Self::Variable(name.units().collect()),
            Effect::ChatField { field, .. } => Self::Chat(field.units().collect()),
            Effect::CharacterField { field, .. } | Effect::CharacterValue { field, .. } => Self::Character(field.units().collect()),
            Effect::PersonaPrompt { .. } => Self::Persona,
            Effect::GlobalVariables { .. } | Effect::ObservedHistory { .. } | Effect::Message(_) => return None,
        })
    }
}

/// Whether both write the same variable or field, or the persona prompt.
pub fn same_name(left: &Effect, right: &Effect) -> bool { Name::of(left).is_some_and(|name| Name::of(right) == Some(name)) }

/// Where the last write of each thing stands in a list.
#[derive(Debug, Default)]
pub struct Places {
    names: HashMap<Name, usize>,
    /// The text (`false`) or role (`true`) of the message at an index, until an edit moves a message.
    rows: HashMap<(u64, bool), usize>,
    /// The last write of the whole message list, when no other message edit follows it.
    list: Option<usize>,
}

fn stands<K: Eq + Hash>(places: &mut HashMap<K, usize>, key: K, next: usize) -> Option<usize> {
    let known = places.get(&key).copied();
    if known.is_none() { places.insert(key, next); }
    known
}

impl Places {
    /// Where the write that `effect` replaces stands. Without one, `effect` stands at `next` from now on.
    pub fn replaced(&mut self, effect: &Effect, next: usize) -> Option<usize> {
        match effect {
            // Such a write changes what the variables or the message edits before it left.
            Effect::ChatField { field, .. } if field.equals_ascii(b"scriptstate") || field.equals_ascii(b"message") => {
                *self = Self::default();
                return None;
            }
            Effect::Message(edit) => self.message(edit, next),
            effect => stands(&mut self.names, Name::of(effect)?, next),
        }
    }

    /// [`Places::replaced`] for a chat variable that is not an [`Effect`] yet.
    pub fn variable(&mut self, name: &[u16], next: usize) -> Option<usize> {
        stands(&mut self.names, Name::Variable(name.to_vec()), next)
    }

    /// The next write of a message or of the message list stands on its own.
    pub fn forget_messages(&mut self) {
        self.rows.clear();
        self.list = None;
    }

    /// The next write of the variable stands on its own.
    pub fn forget_variable(&mut self, name: &[u16]) { self.names.remove(&Name::Variable(name.to_vec())); }

    fn message(&mut self, edit: &MessageEdit, next: usize) -> Option<usize> {
        let list = self.list.take();
        let (index, role) = match edit {
            MessageEdit::SetData { index, .. } => (*index, false),
            MessageEdit::SetRole { index, .. } => (*index, true),
            MessageEdit::SetId { .. } => return None,
            MessageEdit::Replace { .. } => {
                self.rows.clear();
                self.list = list.or(Some(next));
                return list;
            }
            MessageEdit::Cut { .. } | MessageEdit::Remove { .. } | MessageEdit::Append { .. } | MessageEdit::Insert { .. } => {
                self.rows.clear();
                return None;
            }
        };
        // Any other index can name a message that a plain one names too.
        if index < 0.0 || index.fract() != 0.0 || index >= 9_007_199_254_740_992.0 {
            self.rows.clear();
            return None;
        }
        stands(&mut self.rows, (index as u64, role), next)
    }
}

/// A run's pending writes, each in the place of the first one it replaced.
#[derive(Debug, Default)]
pub struct Writes { effects: Vec<Effect>, places: Places }

impl Writes {
    /// Returns where the write stands.
    pub fn push(&mut self, effect: Effect) -> usize {
        let next = self.effects.len();
        match self.places.replaced(&effect, next) {
            Some(at) => { self.effects[at] = effect; at }
            None => { self.effects.push(effect); next }
        }
    }

    pub fn take(&mut self) -> Vec<Effect> {
        self.places = Places::default();
        std::mem::take(&mut self.effects)
    }

    /// Takes the writes `taken` accepts and keeps the others.
    pub fn take_if(&mut self, taken: impl Fn(&Effect) -> bool) -> Vec<Effect> {
        let (taken, kept) = self.take().into_iter().partition(taken);
        self.extend::<Vec<_>>(kept);
        taken
    }

    /// Puts `edits` in the place of the message edits.
    pub fn set_messages(&mut self, edits: Vec<Effect>) {
        self.take_if(|effect| matches!(effect, Effect::Message(_)));
        self.extend(edits);
    }
}

impl Extend<Effect> for Writes {
    fn extend<T: IntoIterator<Item = Effect>>(&mut self, effects: T) { for effect in effects { self.push(effect); } }
}

impl Deref for Writes {
    type Target = [Effect];
    fn deref(&self) -> &[Effect] { &self.effects }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::{Budget, Limits};
    use crate::chat::MessageRole;
    use crate::text::Text;
    use crate::value::Value;
    use std::sync::Arc;

    fn text(value: &str) -> Text {
        let limits = Limits { max_owned_bytes: 1 << 16, max_json_bytes: 1 << 10, max_text_units: 1 << 10, max_values: 16, max_depth: 4, max_work: 1 << 16 };
        Text::from_str(value, &Budget::new(limits, Arc::default()).unwrap()).unwrap()
    }
    fn value(value: &str) -> Value { Value::Text(text(value)) }
    fn data(index: f64, data: &str) -> Effect { Effect::Message(MessageEdit::SetData { index, data: value(data) }) }
    fn append(data: &str) -> Effect { Effect::Message(MessageEdit::Append { role: MessageRole::User, data: value(data), chat_id: text("id") }) }
    fn list(data: &str) -> Effect { Effect::Message(MessageEdit::Replace { messages: value(data) }) }

    fn shown(writes: &Writes) -> Vec<String> {
        let text = |value: &Value| match value { Value::Text(text) => text.as_unicode().unwrap().to_owned(), _ => String::new() };
        writes.iter().map(|effect| match effect {
            Effect::ChatVariable { name, value } => format!("{}={}", name.as_unicode().unwrap(), text(value)),
            Effect::ChatField { field, value } | Effect::CharacterValue { field, value } => format!("{}:{}", field.as_unicode().unwrap(), text(value)),
            Effect::CharacterField { field, value } => format!("{}:{}", field.as_unicode().unwrap(), value.as_unicode().unwrap()),
            Effect::PersonaPrompt { value } => format!("persona:{}", text(value)),
            Effect::GlobalVariables { .. } => "globals".into(),
            Effect::ObservedHistory { .. } => "history".into(),
            Effect::Message(MessageEdit::SetData { index, data }) => format!("{index}<{}", text(data)),
            Effect::Message(MessageEdit::SetRole { index, .. }) => format!("{index}<role"),
            Effect::Message(MessageEdit::Append { data, .. }) => format!("+{}", text(data)),
            Effect::Message(MessageEdit::Replace { messages }) => format!("all<{}", text(messages)),
            Effect::Message(_) => "edit".into(),
        }).collect()
    }

    fn of(effects: Vec<Effect>) -> Vec<String> {
        let mut writes = Writes::default();
        writes.extend(effects);
        shown(&writes)
    }

    #[test]
    fn the_last_write_of_a_name_takes_the_place_of_the_first() {
        let variable = |name: &str, data: &str| Effect::ChatVariable { name: text(name), value: value(data) };
        assert_eq!(of(vec![
            variable("a", "1"), variable("note", "2"), Effect::ChatField { field: text("note"), value: value("n1") },
            Effect::CharacterField { field: text("desc"), value: text("d1") }, Effect::PersonaPrompt { value: value("p1") },
            variable("a", "3"), Effect::PersonaPrompt { value: value("p2") }, Effect::CharacterValue { field: text("desc"), value: value("d2") },
            Effect::ChatField { field: text("note"), value: value("n2") }, variable("b", "4"),
        ]), ["a=3", "note=2", "note:n2", "desc:d2", "persona:p2", "b=4"]);
        // The whole state takes the variables before it away.
        let state = |data: &str| Effect::ChatField { field: text("scriptstate"), value: value(data) };
        assert_eq!(of(vec![variable("a", "1"), state("x"), variable("a", "2"), state("y"), variable("a", "3"), variable("a", "4")]),
            ["a=1", "scriptstate:x", "a=2", "scriptstate:y", "a=4"]);
    }

    #[test]
    fn a_message_edit_replaces_an_earlier_one_only_while_no_message_moved() {
        let role = |index| Effect::Message(MessageEdit::SetRole { index, role: MessageRole::User });
        assert_eq!(of(vec![data(1.0, "a"), data(2.0, "b"), role(1.0), data(1.0, "c"), role(1.0)]), ["1<c", "2<b", "1<role"]);
        assert_eq!(of(vec![data(1.0, "a"), append("x"), data(1.0, "b"), data(1.0, "c")]), ["1<a", "+x", "1<c"]);
        // Index -1 can name the message at 2, and index 2.5 names it.
        assert_eq!(of(vec![data(2.0, "a"), data(-1.0, "b"), data(2.0, "c")]), ["2<a", "-1<b", "2<c"]);
        assert_eq!(of(vec![data(2.0, "a"), data(2.5, "b"), data(2.0, "c")]), ["2<a", "2.5<b", "2<c"]);
        assert_eq!(of(vec![data(0.0, "a"), list("x"), list("y"), data(0.0, "b"), list("z")]), ["0<a", "all<y", "0<b", "all<z"]);
    }

    #[test]
    fn writes_left_after_a_partial_take_are_still_replaced() {
        let mut writes = Writes::default();
        writes.extend([data(0.0, "a"), Effect::PersonaPrompt { value: value("p") }, append("x"), data(1.0, "b")]);
        assert_eq!(writes.take_if(|effect| !matches!(effect, Effect::Message(_))).len(), 1);
        assert_eq!(writes.push(data(1.0, "c")), 2);
        assert_eq!(writes.push(Effect::PersonaPrompt { value: value("q") }), 3);
        assert_eq!(shown(&writes), ["0<a", "+x", "1<c", "persona:q"]);
        assert_eq!(writes.take().len(), 4);
        assert_eq!(writes.push(data(1.0, "d")), 0);
    }
}
