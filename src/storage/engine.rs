use super::scheme::{IndexFields, build_schema};
use std::collections::HashSet;
use std::path::Path;
use tantivy::collector::TopDocs;
use tantivy::doc;
use tantivy::query::QueryParser;
use tantivy::schema::*;
use tantivy::{Index, IndexReader, IndexWriter, ReloadPolicy, TantivyDocument};

pub struct SearchEngine {
    pub index: Index,
    pub fields: IndexFields,
    pub writer: Option<IndexWriter>,
    pub reader: IndexReader,
    pub num_threads: usize,
    pub memory_per_thread: usize,
}

impl SearchEngine {
    /// Opens an existing index for searching without creating or modifying files.
    pub fn open_for_search<P: AsRef<Path>>(index_path: P) -> tantivy::Result<Self> {
        let dir = tantivy::directory::MmapDirectory::open(index_path)?;
        let index = Index::open(dir)?;
        let schema = index.schema();
        if schema != build_schema().schema || !index.validate_checksum()?.is_empty() {
            return Err(tantivy::TantivyError::InvalidArgument(
                "Index checksum or schema mismatch".into(),
            ));
        }
        let path = schema.get_field("path")?;
        let content = schema.get_field("content")?;
        let fields = IndexFields {
            schema,
            path,
            content,
        };
        // Each CLI search opens a fresh snapshot. Do not watch a directory being swapped.
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;

        Ok(Self {
            index,
            fields,
            writer: None,
            reader,
            num_threads: 1,
            memory_per_thread: 15_000_000,
        })
    }

    pub fn new<P: AsRef<Path>>(
        index_path: P,
        num_threads: usize,
        memory_per_thread: usize,
    ) -> tantivy::Result<Self> {
        let fields = build_schema();

        std::fs::create_dir_all(&index_path)?;

        let dir = tantivy::directory::MmapDirectory::open(index_path)?;
        let index = Index::open_or_create(dir, fields.schema.clone())?;

        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;

        Ok(Self {
            index,
            fields,
            writer: None,
            reader,
            num_threads,
            memory_per_thread,
        })
    }

    fn ensure_writer(&mut self) -> tantivy::Result<&mut IndexWriter> {
        if self.writer.is_none() {
            let writer = self
                .index
                .writer_with_num_threads(self.num_threads, self.memory_per_thread)?;
            self.writer = Some(writer);
        }
        self.writer
            .as_mut()
            .ok_or_else(|| tantivy::TantivyError::InvalidArgument("Writer unavailable".into()))
    }

    pub fn add_document(&mut self, file_path: &str, content: &str) -> tantivy::Result<()> {
        let path_field = self.fields.path;
        let content_field = self.fields.content;

        let writer = self.ensure_writer()?;

        writer.add_document(doc!(
            path_field => file_path,
            content_field => content,
        ))?;

        Ok(())
    }

    pub fn commit(&mut self) -> tantivy::Result<()> {
        if let Some(writer) = self.writer.as_mut() {
            writer.commit()?;
        }
        Ok(())
    }

    pub fn finish_indexing(&mut self) -> tantivy::Result<()> {
        if let Some(writer) = self.writer.take() {
            writer.wait_merging_threads()?;
        }
        Ok(())
    }

    pub fn search(&self, query_str: &str, limit: usize) -> tantivy::Result<Vec<String>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let searcher = self.reader.searcher();
        let query_parser = QueryParser::for_index(&self.index, vec![self.fields.content]);

        // Lenient parsing: stray quotes, brackets or colons in a user query
        // must not turn into a hard error.
        let (query, errors) = query_parser.parse_query_lenient(query_str);

        if !errors.is_empty() {
            eprintln!("[WARN] Query parsed with corrections");
        } // Adaptive over-fetch: several chunks of one large file can match with
        // higher scores than other files, so grow the TopDocs window up to a
        // bounded ceiling until `limit` distinct files are collected.
        let mut fetch_limit = limit.saturating_mul(20).max(200);
        let max_fetch = limit.saturating_mul(500).max(5_000);
        let mut results: Vec<String> = Vec::with_capacity(limit);
        let mut seen: HashSet<String> = HashSet::with_capacity(limit);

        loop {
            let top_docs = searcher.search(&query, &TopDocs::with_limit(fetch_limit))?;
            results.clear();
            seen.clear();

            for (_score, doc_address) in &top_docs {
                let retrieved_doc: TantivyDocument = searcher.doc(*doc_address)?;

                if let Some(OwnedValue::Str(path_str)) = retrieved_doc.get_first(self.fields.path) {
                    let file_path = strip_chunk_suffix(path_str).to_string();
                    if seen.insert(file_path.clone()) {
                        results.push(file_path);
                        if results.len() == limit {
                            return Ok(results);
                        }
                    }
                }
            }

            if top_docs.len() < fetch_limit || fetch_limit >= max_fetch {
                break;
            }
            fetch_limit = fetch_limit.saturating_mul(2).min(max_fetch);
        }

        Ok(results)
    }
}

/// `dir/file.txt#chunk3` -> `dir/file.txt`. A name that merely ends in
/// `#chunk` (no digits after it) is returned unchanged.
fn strip_chunk_suffix(path: &str) -> &str {
    match path.rfind("#chunk") {
        Some(pos) => {
            let digits = &path[pos + "#chunk".len()..];
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                &path[..pos]
            } else {
                path
            }
        }
        None => path,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{SearchEngine, strip_chunk_suffix};

    #[test]
    fn strip_chunk_suffix_only_strips_numeric_suffix() {
        assert_eq!(strip_chunk_suffix("a/b.txt#chunk1"), "a/b.txt");
        assert_eq!(strip_chunk_suffix("a/b.txt#chunk42"), "a/b.txt");
        assert_eq!(strip_chunk_suffix("a/b.txt#chunk"), "a/b.txt#chunk");
        assert_eq!(strip_chunk_suffix("a/b.txt#chunkx"), "a/b.txt#chunkx");
        assert_eq!(strip_chunk_suffix("a/b.txt"), "a/b.txt");
    }

    #[test]
    fn open_for_search_does_not_create_index_in_empty_dir() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "gistfind-engine-readonly-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();

        assert!(SearchEngine::open_for_search(&dir).is_err());
        assert!(!dir.join("meta.json").exists());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn search_limit_zero_returns_empty() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "gistfind-engine-zero-{}-{nonce}",
            std::process::id()
        ));
        let mut engine = SearchEngine::new(&dir, 1, 15_000_000).unwrap();
        engine.add_document("doc.txt", "hello world").unwrap();
        engine.commit().unwrap();
        engine.finish_indexing().unwrap();
        drop(engine);

        let reader = SearchEngine::open_for_search(&dir).unwrap();
        assert!(reader.search("hello", 0).unwrap().is_empty());
        assert_eq!(reader.search("hello", 1).unwrap(), vec!["doc.txt"]);
        drop(reader);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn adaptive_top_docs_deduplicates_beyond_initial_window() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "gistfind-engine-adaptive-{}-{nonce}",
            std::process::id()
        ));
        let mut engine = SearchEngine::new(&dir, 1, 15_000_000).unwrap();
        // Add 250 chunks of one file with higher term frequency than the second file.
        for i in 1..=250 {
            engine
                .add_document(
                    &format!("big.log#chunk{i}"),
                    "target target target target target",
                )
                .unwrap();
        }
        engine.add_document("other.txt", "target").unwrap();
        engine.commit().unwrap();
        engine.finish_indexing().unwrap();
        drop(engine);

        let reader = SearchEngine::open_for_search(&dir).unwrap();
        let results = reader.search("target", 2).unwrap();
        assert_eq!(results.len(), 2, "got: {results:?}");
        assert!(results.contains(&"big.log".to_string()));
        assert!(results.contains(&"other.txt".to_string()));
        drop(reader);

        fs::remove_dir_all(dir).unwrap();
    }
}
