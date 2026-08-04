use std::collections::{HashMap, HashSet};
use std::path::Path;

use jieba_rs::Jieba;

use crate::embedding::{cosine_similarity, mean_vector};

#[derive(Debug, Clone)]
pub struct TagCandidate {
    pub value: String,
    pub lexical_score: f32,
}

pub fn candidates(
    stem: &str,
    relative_path: &Path,
    metadata_text: &str,
    content: &str,
    limit: usize,
) -> Vec<TagCandidate> {
    let mut scores = HashMap::<String, f32>::new();
    add_tokens(&mut scores, stem, 8.0, 4);
    for component in relative_path
        .parent()
        .into_iter()
        .flat_map(Path::components)
    {
        add_tokens(
            &mut scores,
            &component.as_os_str().to_string_lossy(),
            5.0,
            3,
        );
    }
    add_tokens(&mut scores, metadata_text, 3.0, 2);
    add_tokens(
        &mut scores,
        &content.chars().take(50_000).collect::<String>(),
        1.0,
        1,
    );

    let mut values: Vec<_> = scores
        .into_iter()
        .map(|(value, lexical_score)| TagCandidate {
            value,
            lexical_score,
        })
        .collect();
    values.sort_by(|left, right| right.lexical_score.total_cmp(&left.lexical_score));
    values.truncate(limit);
    values
}

fn add_tokens(scores: &mut HashMap<String, f32>, text: &str, weight: f32, cap: u32) {
    let jieba = Jieba::new();
    let mut seen = HashMap::<String, u32>::new();
    for token in jieba.cut(text, false) {
        let token = normalize(token);
        if !valid_token(&token) {
            continue;
        }
        let count = seen.entry(token.clone()).or_default();
        if *count < cap {
            *scores.entry(token).or_default() += weight;
            *count += 1;
        }
    }
}

fn normalize(value: &str) -> String {
    value
        .trim_matches(|ch: char| !ch.is_alphanumeric() && ch != '-' && ch != '_')
        .to_lowercase()
}

fn valid_token(value: &str) -> bool {
    let length = value.chars().count();
    if !(2..=40).contains(&length) || value.chars().all(|ch| ch.is_numeric()) {
        return false;
    }
    !STOP_WORDS.contains(&value)
}

const STOP_WORDS: &[&str] = &[
    "and", "are", "for", "from", "into", "that", "the", "this", "with", "you", "your", "一个",
    "以及", "使用", "可以", "文件", "进行", "这个", "通过", "内容", "我们", "需要", "其中",
];

pub fn rank_with_embeddings(
    candidates: &[TagCandidate],
    candidate_vectors: &[Vec<f32>],
    document_vectors: &[Vec<f32>],
    dimension: usize,
    max_tags: usize,
    lambda: f32,
) -> Vec<String> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let centroid = mean_vector(document_vectors, dimension);
    let max_lexical = candidates
        .iter()
        .map(|candidate| candidate.lexical_score)
        .fold(1.0_f32, f32::max);
    let relevance: Vec<f32> = candidates
        .iter()
        .zip(candidate_vectors)
        .map(|(candidate, vector)| {
            let semantic = (cosine_similarity(vector, &centroid) + 1.0) / 2.0;
            0.65 * semantic + 0.35 * (candidate.lexical_score / max_lexical)
        })
        .collect();

    let mut selected = Vec::<usize>::new();
    let mut remaining: HashSet<usize> = (0..candidates.len()).collect();
    while selected.len() < max_tags && !remaining.is_empty() {
        let best = remaining.iter().copied().max_by(|left, right| {
            let score = |index: usize| {
                let redundancy = selected
                    .iter()
                    .map(|selected| {
                        cosine_similarity(&candidate_vectors[index], &candidate_vectors[*selected])
                    })
                    .fold(0.0_f32, f32::max);
                lambda * relevance[index] - (1.0 - lambda) * redundancy
            };
            score(*left).total_cmp(&score(*right))
        });
        let Some(best) = best else { break };
        remaining.remove(&best);
        selected.push(best);
    }
    selected
        .into_iter()
        .map(|index| candidates[index].value.clone())
        .collect()
}

pub fn rank_lexical(candidates: &[TagCandidate], max_tags: usize) -> Vec<String> {
    candidates
        .iter()
        .take(max_tags)
        .map(|candidate| candidate.value.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filename_tokens_are_candidates() {
        let values = candidates(
            "surrealdb-local-search",
            Path::new("docs/design.md"),
            "Rust architecture",
            "Full text and vector retrieval",
            20,
        );
        assert!(values.iter().any(|value| value.value.contains("surrealdb")));
    }
}
