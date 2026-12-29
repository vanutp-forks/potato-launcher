use std::{
    hash::{Hash, Hasher},
    mem,
};

use gpui::{Pixels, ShapedLine, SharedString, TextRun, Window};
use rustc_hash::FxHashMap;

/// Lines per generation. A line unused for a whole generation is dropped.
const GENERATION_SIZE: usize = 1024;

#[derive(PartialEq)]
struct Key {
    text: SharedString,
    font_size: Pixels,
    runs: Vec<TextRun>,
}

impl Eq for Key {}

impl Hash for Key {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.text.hash(state);
        f32::from(self.font_size).to_bits().hash(state);
        for run in &self.runs {
            run.len.hash(state);
        }
    }
}

/// Shaped lines kept across frames. GPUI's line layout cache only keeps the previous frame, so
/// without this every row scrolled back into view is shaped again.
#[derive(Default)]
pub(crate) struct ShapedLineCache {
    current: FxHashMap<Key, ShapedLine>,
    previous: FxHashMap<Key, ShapedLine>,
}

impl ShapedLineCache {
    pub(crate) fn shape(
        &mut self,
        text: SharedString,
        font_size: Pixels,
        runs: &[TextRun],
        window: &Window,
    ) -> ShapedLine {
        let key = Key {
            text,
            font_size,
            runs: runs.to_vec(),
        };
        if let Some(line) = self.current.get(&key) {
            return line.clone();
        }
        let line = self.previous.remove(&key).unwrap_or_else(|| {
            window
                .text_system()
                .shape_line(key.text.clone(), font_size, runs, None)
        });
        if self.current.len() >= GENERATION_SIZE {
            self.previous = mem::take(&mut self.current);
        }
        self.current.insert(key, line.clone());
        line
    }
}
