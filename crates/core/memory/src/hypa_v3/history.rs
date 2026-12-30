use super::*;

pub(super) enum Chats {
    Resident { rows: Vec<PromptMessage>, raw: OwnedVec<(usize, Value)> },
    Paged(Arc<dyn PreparedHistory>),
}

impl Chats {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Resident { rows, .. } => rows.len(),
            Self::Paged(source) => source.len(),
        }
    }

    pub(super) fn with_row<T>(&self, at: usize, budget: &Budget, read: impl FnOnce(&PromptMessage) -> Result<T, StageError>)
        -> Result<T, StageError> {
        match self {
            Self::Resident { rows, .. } => read(&rows[at]),
            Self::Paged(source) => {
                let row = source.row(at, budget)?;
                let _vectors = budget.reserve_owned(row.retained_vec_bytes())?;
                read(&row)
            }
        }
    }

    pub(super) fn count(&self, at: usize, tokenizer: &mut impl TokenCounter, budget: &Budget) -> Result<Step<u32>, StageError> {
        if let Self::Paged(source) = self {
            if let Some(count) = source.meta(at, budget)?.first_count { return Ok(Step::Done(count)); }
        }
        self.with_row(at, budget, |chat| tokenizer.count(TokenInput::Message(chat), budget))
    }

    pub(super) fn memo_key(&self, at: usize, budget: &Budget) -> Result<Option<Key>, StageError> {
        let lookup = |memo: Option<&Text>, raw: Option<&Value>| match raw {
            Some(raw) => Key::of(raw, budget),
            None => Ok(Some(Key::memo(memo, budget)?)),
        };
        match self {
            Self::Resident { rows, raw } => {
                let raw = raw.as_slice();
                lookup(rows[at].memo.as_ref(), raw_memo(raw, at).map(|i| &raw[i].1))
            }
            Self::Paged(source) => {
                let meta = source.meta(at, budget)?;
                lookup(meta.memo.as_ref(), meta.raw_memo.as_ref())
            }
        }
    }

    // Pin the exact typed IDs before a summary can be paid for. No page is read to accept the answer.
    pub(super) fn batch_memo(&mut self, at: usize, exclude_users: bool, budget: &Budget) -> Result<Option<Value>, StageError> {
        let skip = |chat: &PromptMessage, raw: bool| -> Result<bool, StageError> {
            Ok(chat.name.as_ref().is_some_and(|name| name.equals_ascii(b"example_user") || name.equals_ascii(b"example_assistant"))
                || (!raw && (is(&chat.memo, "NewChatExample") || is(&chat.memo, "NewChat")))
                || whitespace_only(&chat.content, budget)?
                || (exclude_users && matches!(chat.role, Role::User)))
        };
        match self {
            Self::Resident { rows, raw } => {
                let index = raw_memo(raw.as_slice(), at);
                if skip(&rows[at], index.is_some())? { return Ok(None); }
                Ok(Some(match index {
                    Some(i) => std::mem::replace(&mut raw.as_mut_slice()[i].1, Value::Undefined),
                    None => match &rows[at].memo {
                        Some(memo) => Value::Text(memo.copy(budget)?),
                        None => Value::Undefined,
                    },
                }))
            }
            Self::Paged(source) => {
                let meta = source.meta(at, budget)?;
                if self.with_row(at, budget, |chat| skip(chat, meta.raw_memo.is_some()))? { return Ok(None); }
                Ok(Some(meta.raw_memo.unwrap_or_else(|| meta.memo.map_or(Value::Undefined, Value::Text))))
            }
        }
    }

    pub(super) fn tail(&mut self, start: usize, message: Option<PromptMessage>, budget: &Budget)
        -> Result<(Vec<PromptMessage>, OwnedVec<Charge>), StageError> {
        let capacity = self.len().saturating_sub(start).checked_add(usize::from(message.is_some())).ok_or_else(limit)?;
        let mut charges = OwnedVec::new(budget)?;
        charges.push(budget.reserve_owned(capacity.checked_mul(size_of::<PromptMessage>())
            .and_then(|n| n.checked_add(size_of::<Effect>())).ok_or_else(limit)?)?)?;
        let mut output = Vec::new();
        output.try_reserve_exact(capacity).map_err(|_| StageError::Limit(Cow::Borrowed("allocation")))?;
        if let Some(mut message) = message {
            message.memo = Some(text("supaMemory", budget)?);
            output.push(message);
        }
        match self {
            Self::Resident { rows, .. } => {
                for (position, chat) in std::mem::take(rows).into_iter().enumerate() {
                    budget.work(1)?;
                    if position >= start { output.push(chat); }
                }
            }
            Self::Paged(source) => {
                for position in start..source.len() {
                    budget.work(1)?;
                    let row = source.row(position, budget)?;
                    let bytes = row.retained_vec_bytes();
                    if bytes > 0 { charges.push(budget.reserve_owned(bytes)?)?; }
                    output.push(row);
                }
            }
        }
        Ok((output, charges))
    }

    pub(super) fn on_error(self) -> Vec<PromptMessage> {
        match self {
            Self::Resident { rows, .. } => rows,
            // The prompt discards the failed output after absorbing its effects.
            Self::Paged(_) => Vec::new(),
        }
    }
}

pub(super) struct Batch {
    pub(super) positions: OwnedVec<usize>,
    pub(super) memos: OwnedVec<Value>,
}

impl Batch {
    pub(super) fn new(budget: &Budget) -> Result<Self, StageError> {
        Ok(Self { positions: OwnedVec::new(budget)?, memos: OwnedVec::new(budget)? })
    }

    pub(super) fn input(&self, chats: &Chats, budget: &Budget) -> Result<Text, StageError> {
        messages(chats, self.positions.as_slice(), budget)
    }
}
