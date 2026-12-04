use std::collections::{HashSet, VecDeque};

use serde::Deserialize;
use serde_json::{value::RawValue, Value};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct QueueContent {
    digest: [u8; 32],
    len: usize,
}

impl QueueContent {
    fn new(text: &str) -> Self {
        Self {
            digest: Sha256::digest(text).into(),
            len: text.len(),
        }
    }
}

#[derive(Debug, Default)]
pub(super) enum QueueObservation {
    #[default]
    Unrelated,
    TurnBoundary,
    UserPrompt,
    Enqueue(Option<QueueContent>),
    Dequeue,
    Remove(Option<QueueContent>),
    OtherOperation,
}

impl QueueObservation {
    pub(super) fn is_operation(&self) -> bool {
        matches!(
            self,
            Self::Enqueue(_) | Self::Dequeue | Self::Remove(_) | Self::OtherOperation
        )
    }
}

#[derive(Deserialize)]
struct QueueRecord<'a> {
    operation: Option<String>,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
    role: Option<String>,
    #[serde(rename = "isMeta")]
    is_meta: Option<Value>,
    #[serde(borrow)]
    message: Option<&'a RawValue>,
    origin: Option<Value>,
}

pub(super) fn parse_queue_record(
    bytes: &[u8],
) -> Result<(QueueObservation, Option<String>), serde_json::Error> {
    let record: QueueRecord<'_> = serde_json::from_slice(bytes)?;
    let content = record
        .content
        .filter(|value| value.get().starts_with('"'))
        .map(|value| serde_json::from_str::<String>(value.get()))
        .transpose()?;
    let fingerprint = content
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .map(QueueContent::new);
    let operation = match record.operation.as_deref() {
        Some("enqueue") => QueueObservation::Enqueue(fingerprint),
        Some("dequeue") => QueueObservation::Dequeue,
        Some("remove") => QueueObservation::Remove(fingerprint),
        _ => QueueObservation::OtherOperation,
    };
    let human_enqueue = matches!(operation, QueueObservation::Enqueue(_))
        && record.role.as_deref().is_none_or(|role| role == "user")
        && record.message.is_none();
    Ok((
        operation,
        content.filter(|text| {
            human_enqueue && is_human_prompt(text, record.is_meta.as_ref(), record.origin.as_ref())
        }),
    ))
}

pub(super) fn is_human_prompt(text: &str, is_meta: Option<&Value>, origin: Option<&Value>) -> bool {
    let text = text.trim();
    if text.is_empty() || is_meta.is_some_and(|value| value != false) {
        return false;
    }
    if let Some(origin) = origin {
        return origin.get("kind").and_then(Value::as_str) == Some("human");
    }
    if text.starts_with("[Request interrupted by user") {
        return false;
    }
    // Older queue records can lack an origin even for provider-generated text.
    let tag = text.strip_prefix('<').and_then(|value| {
        value
            .split(|c: char| c == '>' || c.is_ascii_whitespace())
            .next()
    });
    !matches!(
        tag,
        Some(
            "task-notification"
                | "system-reminder"
                | "local-command-caveat"
                | "local-command-stdout"
                | "user-prompt-submit-hook"
                | "teammate-message"
        )
    )
}

#[derive(Clone, Copy)]
struct Enqueue {
    ordinal: u64,
    content: Option<QueueContent>,
    retained: bool,
}

#[derive(Default)]
pub(super) struct QueueScan {
    pending: VecDeque<Enqueue>,
    dequeued: Vec<Enqueue>,
    plan: QueuePlan,
}

#[derive(Default)]
pub(super) struct QueuePlan {
    delivered: HashSet<u64>,
    canceled: HashSet<u64>,
    pub(super) unsettled: bool,
}

impl QueuePlan {
    pub(super) fn delivered(&self, ordinal: u64) -> bool {
        self.delivered.contains(&ordinal)
    }

    pub(super) fn canceled(&self, ordinal: u64) -> bool {
        self.canceled.contains(&ordinal)
    }
}

impl QueueScan {
    pub(super) fn observe(
        &mut self,
        observation: &QueueObservation,
        ordinal: u64,
        body: Option<&str>,
    ) {
        match observation {
            QueueObservation::Enqueue(content) => {
                self.dequeued.retain(|entry| entry.retained);
                self.pending.push_back(Enqueue {
                    ordinal,
                    content: *content,
                    retained: body.is_some(),
                });
            }
            QueueObservation::Dequeue => {
                self.dequeued.extend(self.pending.pop_front());
            }
            QueueObservation::Remove(Some(content)) => self.cancel(*content),
            QueueObservation::UserPrompt => {
                if let Some(body) = body {
                    self.match_delivery(body);
                }
                self.dequeued.retain(|entry| entry.retained);
            }
            QueueObservation::TurnBoundary => self.dequeued.clear(),
            _ => {}
        }
    }

    pub(super) fn finish(mut self) -> QueuePlan {
        // A later dequeue or turn can still settle these source records.
        self.plan.unsettled = !self.pending.is_empty() || !self.dequeued.is_empty();
        self.plan
    }

    fn cancel(&mut self, content: QueueContent) {
        let mut matches = self
            .pending
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.content == Some(content));
        if let Some((index, _)) = matches.next() {
            if matches.next().is_none() {
                if let Some(entry) = self.pending.remove(index).filter(|entry| entry.retained) {
                    self.plan.canceled.insert(entry.ordinal);
                }
            }
        }
    }

    fn match_delivery(&mut self, body: &str) {
        // Claude can publish several dequeued prompts as one text-block message.
        // Match the entire body against the ordered batch before considering a
        // single prompt so repeated elements in a confirmed batch stay distinct.
        if self.dequeued.len() > 1 && self.matches_batch(body) {
            self.plan.delivered.extend(
                self.dequeued
                    .iter()
                    .filter(|entry| entry.retained)
                    .map(|entry| entry.ordinal),
            );
            self.dequeued.clear();
            return;
        }

        let content = QueueContent::new(body);
        if let Some(index) = self
            .dequeued
            .iter()
            .position(|entry| entry.retained && entry.content == Some(content))
        {
            let entry = self.dequeued.remove(index);
            self.plan.delivered.insert(entry.ordinal);
        }
    }

    fn matches_batch(&self, mut body: &str) -> bool {
        for (index, entry) in self.dequeued.iter().enumerate() {
            let Some(content) = entry.content.filter(|_| entry.retained) else {
                return false;
            };
            if index != 0 {
                let Some(tail) = body.strip_prefix('\n') else {
                    return false;
                };
                body = tail;
            }
            let Some((text, remaining)) = body.split_at_checked(content.len) else {
                return false;
            };
            if QueueContent::new(text) != content {
                return false;
            }
            body = remaining;
        }
        body.is_empty()
    }
}
