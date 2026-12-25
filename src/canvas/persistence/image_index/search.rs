use std::{collections::HashMap, path::Path};

use bevy::prelude::Image;
use uuid::Uuid;

use super::{BoardDirectory, Error, INDEX_FILE, ImageIndex, IndexApi, OpenAi};
use crate::canvas::settings_menu::SearchLanguage;

pub(in crate::canvas) const RESULT_COUNT: usize = 5;

pub(in crate::canvas) struct SearchHit {
    pub id: Uuid,
    pub asset: String,
    pub thumbnail: Option<Image>,
}

pub(in crate::canvas) enum SearchQuery {
    Voice(Vec<u8>),
    Text(String),
}

pub(in crate::canvas) enum SearchOutcome {
    Transcript(String),
    NoSpeech,
    NoIndexedImages,
    Found(Vec<SearchHit>),
}

pub(in crate::canvas) fn search_images(
    root: &Path,
    candidates: Vec<(Uuid, String)>,
    query: SearchQuery,
    language: SearchLanguage,
    cancelled: impl Fn() -> bool,
    on_transcript: impl FnOnce(String),
) -> Result<SearchOutcome, &'static str> {
    const CANCELLED: &str = "Search cancelled.";
    if cancelled() {
        return Err(CANCELLED);
    }
    let api = OpenAi::from_storage(language)
        .map_err(|()| "Could not read the OpenAI API key.")?
        .ok_or("OpenAI API key missing.")?;
    if cancelled() {
        return Err(CANCELLED);
    }
    let text = match query {
        SearchQuery::Text(text) => text,
        SearchQuery::Voice(wav) => {
            let text = api.transcribe(&wav).map_err(api_error)?.trim().to_owned();
            if text.is_empty() {
                return Ok(SearchOutcome::NoSpeech);
            }
            // Show the transcript even if fetching the embedding subsequently fails.
            on_transcript(text.clone());
            text
        }
    };
    if cancelled() {
        return Err(CANCELLED);
    }
    let index = ImageIndex::read(&root.join(INDEX_FILE)).map_err(|error| {
        bevy::log::warn!("Could not read the image index for search: {error}");
        "Could not read the image index."
    })?;
    let indexed = candidates.iter().filter_map(|(id, asset)| {
        let embedding = index.images.get(asset)?.embedding.as_deref()?;
        Some((*id, asset.as_str(), embedding))
    });
    if indexed.clone().next().is_none() {
        return Ok(SearchOutcome::NoIndexedImages);
    }
    if cancelled() {
        return Err(CANCELLED);
    }
    let mut vectors = api.embed(&[&text]).map_err(api_error)?;
    let query = vectors
        .pop()
        .ok_or("OpenAI returned no search embedding.")?;
    if cancelled() {
        return Err(CANCELLED);
    }
    let directory = BoardDirectory::read_only(root.to_owned());
    let hits = rank_images(&query, indexed)
        .into_iter()
        .map(|(id, asset)| SearchHit {
            id,
            asset: asset.to_owned(),
            thumbnail: directory.read_search_thumbnail(asset).ok(),
        })
        .collect();
    Ok(SearchOutcome::Found(hits))
}

fn api_error(error: Error) -> &'static str {
    match error {
        Error::Http(401 | 403) => "OpenAI denied access.",
        Error::Http(429) => "OpenAI rate limit or quota reached.",
        Error::Http(_) | Error::InvalidResponse => "OpenAI could not process the search.",
        Error::Transport => "Could not reach OpenAI.",
    }
}

fn rank_images<'a>(
    query: &[f32],
    candidates: impl Iterator<Item = (Uuid, &'a str, &'a [f32])>,
) -> Vec<(Uuid, &'a str)> {
    let query_norm = norm(query);
    if query_norm == 0.0 {
        return Vec::new();
    }
    // Multiple placements of the same asset have the same score.
    let mut scores = HashMap::new();
    let mut best = Vec::with_capacity(RESULT_COUNT + 1);
    for (id, asset, embedding) in candidates {
        let score = *scores.entry(asset).or_insert_with(|| {
            let dot: f64 = query
                .iter()
                .zip(embedding)
                .map(|(&a, &b)| f64::from(a) * f64::from(b))
                .sum();
            dot / (query_norm * norm(embedding))
        });
        if !score.is_finite() {
            continue;
        }
        let position = best.partition_point(|&(other_score, other_id, _)| {
            other_score > score || other_score == score && other_id < id
        });
        if position < RESULT_COUNT {
            best.insert(position, (score, id, asset));
            best.truncate(RESULT_COUNT);
        }
    }
    best.into_iter().map(|(_, id, asset)| (id, asset)).collect()
}

fn norm(embedding: &[f32]) -> f64 {
    embedding
        .iter()
        .map(|&value| f64::from(value).powi(2))
        .sum::<f64>()
        .sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_the_top_five_by_cosine_similarity_with_stable_ties() {
        let candidates: [(u128, &str, &[f32]); 8] = [
            (1, "opposite", &[-1.0, 0.0]),
            (4, "close", &[10.0, 1.0]),
            (3, "equal", &[0.1, 0.0]),
            (2, "orthogonal", &[0.0, 4.0]),
            (7, "halfway", &[1.0, 1.0]),
            (6, "zero", &[0.0, 0.0]),
            (5, "aligned", &[100.0, 0.0]),
            (9, "aligned", &[100.0, 0.0]),
        ];
        let matches = rank_images(
            &[1.0, 0.0],
            candidates
                .into_iter()
                .map(|(id, name, value)| (Uuid::from_u128(id), name, value)),
        );
        assert_eq!(
            matches
                .into_iter()
                .map(|(id, _)| id.as_u128())
                .collect::<Vec<_>>(),
            [3, 5, 9, 4, 7],
        );
    }
}
