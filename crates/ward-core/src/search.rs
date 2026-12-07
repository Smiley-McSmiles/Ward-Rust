//! FTS5 full-text search wrapper over `ward_storage::search` and `ward_markup`
//! (mirrors `ward/core/search.py`).

use ward_markup::{parse as parse_markup, to_plain};
use ward_storage::DbHandle;
pub use ward_storage::search::{SearchQuery, fts_expression, parse_search_query};

use crate::models::SearchHit;
use crate::Result;

pub struct SearchService {
    db: DbHandle,
}

impl SearchService {
    pub fn new(db: DbHandle) -> Self {
        Self { db }
    }

    pub async fn search(
        &self,
        query_text: &str,
        chat_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let text = query_text.to_string();
        let hits = self
            .db
            .run(move |db| db.search_messages_text(&text, chat_id, limit))
            .await?;
        Ok(hits)
    }

    pub async fn search_parsed(
        &self,
        query: SearchQuery,
        chat_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let hits = self
            .db
            .run(move |db| db.search_messages(&query, chat_id, limit))
            .await?;
        Ok(hits)
    }
}

/// Convert a message body (Markdown or XEP-0393 styling) to plain text for FTS5 indexing.
pub fn index_text(body: &str, is_markdown: bool) -> String {
    let doc = parse_markup(body, is_markdown);
    let plain = to_plain(&doc);
    if plain.is_empty() && !body.trim().is_empty() {
        body.to_string()
    } else {
        plain
    }
}
