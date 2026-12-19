//! The engine registry: which engines serve each category.
//!
//! Grows as engines are ported. News, images, videos, and books sets are added
//! alongside `text` as their engines land; Google is intentionally absent until
//! Python `ddgs` re-enables it.

use std::sync::Arc;

use crate::engines::{EngineSet, books, images, news, text, videos};
use crate::{
    BooksResult, BooksSearchRequest, ImageResult, ImageSearchRequest, NewsResult,
    NewsSearchRequest, TextResult, TextSearchRequest, VideoResult, VideoSearchRequest,
};

/// All engines, grouped by category.
pub struct EngineRegistry {
    text: EngineSet<TextSearchRequest, TextResult>,
    news: EngineSet<NewsSearchRequest, NewsResult>,
    images: EngineSet<ImageSearchRequest, ImageResult>,
    videos: EngineSet<VideoSearchRequest, VideoResult>,
    books: EngineSet<BooksSearchRequest, BooksResult>,
}

impl EngineRegistry {
    /// Build the registry with every available engine registered.
    /// `bing` is explicitly registered, while `include_bing_in_auto` defaults to `false`
    /// so Bing participates in `auto` search only when explicitly opted in.
    pub fn new() -> Self {
        Self::with_bing_auto(false)
    }

    /// Build the registry with explicit control over whether `bing` participates in `Backend::Auto`.
    pub fn with_bing_auto(include_bing_in_auto: bool) -> Self {
        let mut text_set = EngineSet::new(
            "text",
            vec![
                Arc::new(text::Wikipedia::new()),
                Arc::new(text::Baidu::new()),
                Arc::new(text::Sogou::new()),
                Arc::new(text::Bing::new()),
                Arc::new(text::DuckDuckGo::new()),
                Arc::new(text::Brave::new()),
                Arc::new(text::Grokipedia::new()),
                Arc::new(text::Mojeek::new()),
                Arc::new(text::Yahoo::new()),
                Arc::new(text::Startpage::new()),
            ],
        );
        if !include_bing_in_auto {
            text_set.exclude_from_auto("bing");
        }
        Self {
            text: text_set,
            news: EngineSet::new(
                "news",
                vec![
                    Arc::new(news::DuckDuckGoNews::new()),
                    Arc::new(news::BingNews::new()),
                    Arc::new(news::YahooNews::new()),
                ],
            ),
            images: EngineSet::new(
                "images",
                vec![
                    Arc::new(images::DuckDuckGoImages::new()),
                    Arc::new(images::BingImages::new()),
                ],
            ),
            videos: EngineSet::new("videos", vec![Arc::new(videos::DuckDuckGoVideos::new())]),
            books: EngineSet::new("books", vec![Arc::new(books::AnnasArchive::new())]),
        }
    }

    /// Engines serving text search.
    pub fn text(&self) -> &EngineSet<TextSearchRequest, TextResult> {
        &self.text
    }

    /// Engines serving news search.
    pub fn news(&self) -> &EngineSet<NewsSearchRequest, NewsResult> {
        &self.news
    }

    /// Engines serving image search.
    pub fn images(&self) -> &EngineSet<ImageSearchRequest, ImageResult> {
        &self.images
    }

    /// Engines serving video search.
    pub fn videos(&self) -> &EngineSet<VideoSearchRequest, VideoResult> {
        &self.videos
    }

    /// Engines serving books search.
    pub fn books(&self) -> &EngineSet<BooksSearchRequest, BooksResult> {
        &self.books
    }
}

impl Default for EngineRegistry {
    fn default() -> Self {
        Self::new()
    }
}
