//! tmux's paste buffers: text a pane copied or a command set, held by the
//! server for every session, the newest first.
//!
//! A buffer set without a name is automatic (`buffer0`, `buffer1`, ...);
//! past tmux's `buffer-limit` the oldest automatic one goes. A named buffer
//! stays until it is deleted.

/// tmux's default `buffer-limit`: the automatic buffers kept.
pub const LIMIT: usize = 50;

/// tmux's `list-buffers` format.
pub const LIST_FORMAT: &str = "#{buffer_name}: #{buffer_size} bytes: \"#{buffer_sample}\"";

/// Characters of a buffer `list-buffers` shows.
const SAMPLE_CHARACTERS: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Buffer {
    pub name: String,
    pub text: String,
    automatic: bool,
}

impl Buffer {
    /// A buffer as the server listed it.
    pub fn named(name: String, text: String) -> Self {
        Self {
            name,
            text,
            automatic: false,
        }
    }

    /// The buffer's start on one line, as `list-buffers` shows it: line
    /// breaks and other control characters escaped.
    pub fn sample(&self) -> String {
        let mut sample = String::new();
        for c in self.text.chars().take(SAMPLE_CHARACTERS) {
            match c {
                '\n' => sample.push_str("\\n"),
                '\r' => sample.push_str("\\r"),
                '\t' => sample.push_str("\\t"),
                c if c.is_control() => sample.push_str(&format!("\\{:03o}", c as u32)),
                c => sample.push(c),
            }
        }
        if self.text.chars().count() > SAMPLE_CHARACTERS {
            sample.push_str("...");
        }
        sample
    }

    /// The variables a `list-buffers -F` format names.
    pub fn variables(&self) -> crate::format::Variables {
        [
            ("buffer_name", self.name.clone()),
            ("buffer_size", self.text.len().to_string()),
            ("buffer_sample", self.sample()),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect()
    }
}

/// The server's buffers, the newest first.
#[derive(Debug)]
pub struct Buffers {
    list: Vec<Buffer>,
    next: u32,
}

impl Default for Buffers {
    fn default() -> Self {
        Self::new()
    }
}

impl Buffers {
    pub const fn new() -> Self {
        Self {
            list: Vec::new(),
            next: 0,
        }
    }

    /// Every buffer, the newest first.
    pub fn list(&self) -> &[Buffer] {
        &self.list
    }

    /// The buffer `name` names, or the newest.
    pub fn get(&self, name: Option<&str>) -> Option<&Buffer> {
        match name {
            Some(name) => self.list.iter().find(|buffer| buffer.name == name),
            None => self.list.first(),
        }
    }

    /// tmux's set-buffer: `text` as a new automatic buffer, or as the buffer
    /// `name` names; with `append`, added to the end of that buffer (the
    /// newest when none is named). The buffer set is the newest.
    pub fn set(&mut self, name: Option<&str>, text: &str, append: bool) -> Result<(), String> {
        if text.is_empty() && !append {
            return Err("no data specified".into());
        }
        let found = match name {
            Some(name) => self.list.iter().position(|buffer| buffer.name == name),
            None if append => (!self.list.is_empty()).then_some(0),
            None => None,
        };
        let buffer = match (found, append) {
            (Some(at), true) => {
                let mut buffer = self.list.remove(at);
                buffer.text.push_str(text);
                buffer
            }
            (Some(at), false) => Buffer {
                text: text.to_string(),
                ..self.list.remove(at)
            },
            (None, _) => match name {
                Some(name) => Buffer {
                    name: name.to_string(),
                    text: text.to_string(),
                    automatic: false,
                },
                None => {
                    let buffer = Buffer {
                        name: format!("buffer{}", self.next),
                        text: text.to_string(),
                        automatic: true,
                    };
                    self.next += 1;
                    buffer
                }
            },
        };
        self.list.insert(0, buffer);
        self.limit();
        Ok(())
    }

    /// tmux's delete-buffer: the buffer `name` names, or the newest.
    pub fn delete(&mut self, name: Option<&str>) -> Result<(), String> {
        let at = match name {
            Some(name) => self.list.iter().position(|buffer| buffer.name == name),
            None => (!self.list.is_empty()).then_some(0),
        };
        match at {
            Some(at) => {
                self.list.remove(at);
                Ok(())
            }
            None => Err(no_buffer(name)),
        }
    }

    // The oldest automatic buffers past the limit go.
    fn limit(&mut self) {
        while self.list.iter().filter(|buffer| buffer.automatic).count() > LIMIT {
            if let Some(oldest) = self.list.iter().rposition(|buffer| buffer.automatic) {
                self.list.remove(oldest);
            }
        }
    }
}

/// tmux's error for a buffer that is not there.
pub fn no_buffer(name: Option<&str>) -> String {
    match name {
        Some(name) => format!("no buffer {name}"),
        None => "no buffers".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_buffer_set_without_a_name_is_numbered_and_the_newest() {
        let (first, second) = ("first", "second");
        let mut buffers = Buffers::new();
        buffers.set(None, first, false).unwrap();
        buffers.set(None, second, false).unwrap();
        let names: Vec<&str> = buffers.list().iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, ["buffer1", "buffer0"]);
        assert_eq!(buffers.get(None).unwrap().text, second);
        assert_eq!(buffers.get(Some("buffer0")).unwrap().text, first);
    }

    #[test]
    fn a_named_buffer_is_replaced_or_appended_to_and_becomes_the_newest() {
        let (name, start, more) = ("mine", "start", "-more");
        let mut buffers = Buffers::new();
        buffers.set(Some(name), "old", false).unwrap();
        buffers.set(None, "other", false).unwrap();
        buffers.set(Some(name), start, false).unwrap();
        buffers.set(Some(name), more, true).unwrap();
        let newest = buffers.get(None).unwrap();
        assert_eq!(
            (newest.name.as_str(), newest.text.as_str()),
            (name, "start-more")
        );
        assert_eq!(buffers.list().len(), 2);
    }

    #[test]
    fn past_the_limit_the_oldest_automatic_buffer_goes_and_named_ones_stay() {
        let kept = "kept";
        let mut buffers = Buffers::new();
        buffers.set(Some(kept), kept, false).unwrap();
        for i in 0..=LIMIT {
            buffers.set(None, &i.to_string(), false).unwrap();
        }
        assert!(buffers.get(Some("buffer0")).is_none());
        assert!(buffers.get(Some("buffer1")).is_some());
        assert!(buffers.get(Some(kept)).is_some());
        assert_eq!(buffers.list().len(), LIMIT + 1);
    }

    #[test]
    fn deleting_takes_the_named_buffer_or_the_newest() {
        let mut buffers = Buffers::new();
        buffers.set(None, "a", false).unwrap();
        buffers.set(None, "b", false).unwrap();
        buffers.delete(None).unwrap();
        assert_eq!(buffers.get(None).unwrap().text, "a");
        assert_eq!(buffers.delete(Some("nope")), Err("no buffer nope".into()));
    }

    #[test]
    fn the_sample_is_one_line() {
        let mut buffers = Buffers::new();
        buffers.set(None, "one\ntwo", false).unwrap();
        assert_eq!(buffers.get(None).unwrap().sample(), "one\\ntwo");
    }
}
