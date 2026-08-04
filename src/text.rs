use jieba_rs::Jieba;
use sha2::{Digest, Sha256};

use crate::config::ChunkingConfig;

#[derive(Debug, Clone)]
pub struct TextChunk {
    pub text: String,
    pub line_start: usize,
    pub line_end: usize,
    pub hash: String,
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn sha256_text(text: &str) -> String {
    sha256_bytes(text.as_bytes())
}

pub fn tokenize_for_fts(text: &str) -> String {
    Jieba::new()
        .cut(text, false)
        .into_iter()
        .filter(|token| !token.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn chunks(text: &str, config: &ChunkingConfig) -> Vec<TextChunk> {
    if text.trim().is_empty() {
        return Vec::new();
    }

    let mut result = Vec::new();
    let mut start = 0;
    let mut line_start = 1;
    while start < text.len() {
        let target = advance_chars(text, start, config.max_chars);
        let mut end = if target >= text.len() {
            text.len()
        } else {
            find_break(text, start, target)
        };
        if end <= start {
            end = target.max(next_char_boundary(text, start));
        }

        let slice = text[start..end].trim();
        if !slice.is_empty() {
            let line_end = line_start + slice.bytes().filter(|byte| *byte == b'\n').count();
            result.push(TextChunk {
                text: slice.to_string(),
                line_start,
                line_end,
                hash: sha256_text(slice),
            });
        }
        if end >= text.len() {
            break;
        }

        let overlap_target = retreat_chars(text, end, config.overlap_chars);
        let next_start = overlap_target.max(next_char_boundary(text, start));
        line_start += text[start..next_start]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count();
        start = next_start;
    }
    result
}

fn find_break(text: &str, start: usize, target: usize) -> usize {
    let minimum = char_boundary_at_or_after(text, start + (target.saturating_sub(start) * 3 / 5));
    text[minimum..target]
        .char_indices()
        .rev()
        .find_map(|(offset, ch)| {
            ch.is_whitespace()
                .then_some(minimum + offset + ch.len_utf8())
        })
        .unwrap_or(target)
}

fn char_boundary_at_or_after(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn advance_chars(text: &str, start: usize, count: usize) -> usize {
    text[start..]
        .char_indices()
        .nth(count)
        .map(|(offset, _)| start + offset)
        .unwrap_or(text.len())
}

fn retreat_chars(text: &str, end: usize, count: usize) -> usize {
    let byte_count = text[..end]
        .chars()
        .rev()
        .take(count)
        .map(char::len_utf8)
        .sum::<usize>();
    end.saturating_sub(byte_count)
}

fn next_char_boundary(text: &str, index: usize) -> usize {
    text[index..]
        .chars()
        .next()
        .map(|ch| index + ch.len_utf8())
        .unwrap_or(text.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_unicode_without_losing_progress() {
        let input = "中文内容用于测试分块。\n".repeat(100);
        let output = chunks(
            &input,
            &ChunkingConfig {
                max_chars: 120,
                overlap_chars: 20,
            },
        );
        assert!(output.len() > 2);
        assert!(output.iter().all(|chunk| !chunk.text.is_empty()));
        assert!(output.iter().all(|chunk| chunk.text.chars().count() <= 120));
    }
}
