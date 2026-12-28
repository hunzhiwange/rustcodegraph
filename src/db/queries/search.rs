use super::*;

// Preserve the normal SDK/explore search pool (100 hits, 5x candidates).
// Fixed boundaries keep a new page from re-ranking already returned hits.
const RANK_WINDOW: usize = 500;

// 搜索路径面向 agent 的“先找符号再扩上下文”工作流：优先 FTS，
// 再逐级降级到 LIKE/fuzzy，并在最后用路径与节点类型重新排序。
impl<'db> QueryBuilder<'db> {
    /// Search nodes by name using FTS with LIKE and fuzzy fallbacks.
    pub fn search_nodes(
        &mut self,
        query: &str,
        options: SearchOptions,
    ) -> SqliteResult<Vec<SearchResult>> {
        let limit = options.limit.unwrap_or(100) as usize;
        let offset = options.offset.unwrap_or(0) as usize;
        if limit == 0 {
            return Ok(Vec::new());
        }
        let parsed = parse_query(query);
        let text = &parsed.text;
        let mut filters = SearchFilters::default();
        let mut kinds = options.kinds.unwrap_or_default();
        kinds.extend(parsed.kinds);
        let mut languages = options.languages.unwrap_or_default();
        languages.extend(parsed.languages);
        append_kind_language_filters(
            &mut filters.sql,
            &mut filters.params,
            "nodes.kind",
            "nodes.language",
            &Some(kinds),
            &Some(languages),
        )?;
        let case_sensitive = options.case_sensitive.unwrap_or(false);
        filters.substring(self.db, "file_path", &parsed.path_filters, case_sensitive)?;
        filters.substring(self.db, "name", &parsed.name_filters, case_sensitive)?;
        if case_sensitive && !text.is_empty() {
            filters
                .sql
                .push_str(" AND (instr(nodes.name, ?) > 0 OR instr(nodes.qualified_name, ?) > 0)");
            filters
                .params
                .extend([SqliteValue::from(text), SqliteValue::from(text)]);
        }
        let includes = compile_patterns(options.include_patterns)?;
        let excludes = compile_patterns(options.exclude_patterns)?;
        if !includes.is_empty() || !excludes.is_empty() {
            // Match the distinct paths once, then constrain every search pass
            // with the same set. Ordinary symbol searches skip this query.
            let mut paths = self
                .db
                .prepare("SELECT DISTINCT file_path FROM nodes")?
                .text_column("file_path")?;
            paths.retain(|p| {
                (includes.is_empty() || includes.iter().any(|r| r.is_match(p)))
                    && !excludes.iter().any(|r| r.is_match(p))
            });
            if paths.is_empty() {
                return Ok(Vec::new());
            }
            filters.include_values("file_path", &paths)?;
        }

        // An empty text query is a filtered listing, already ordered in SQL.
        if text.is_empty() {
            return self.search_all_by_filters(&filters, limit, offset);
        }
        // Offset belongs to the final ranked list. Applying it inside each
        // backend can reinsert an earlier exact hit or switch to fuzzy matches
        // when the requested page is past the end.
        let window = limit
            .saturating_add(offset)
            .div_ceil(RANK_WINDOW)
            .saturating_mul(RANK_WINDOW);
        let mut results = self.search_nodes_fts(text, &filters, window)?;
        if results.is_empty() && text.len() >= 2 {
            results = self.search_nodes_like(text, &filters, window)?;
        }
        if results.is_empty() && text.len() >= 3 {
            results = self.search_nodes_fuzzy(text, &filters, window)?;
        }

        if !results.is_empty() {
            // Exact matches always participate in the first window. If an
            // exact hit also occurs later, skip its second occurrence only
            // after ranking so it cannot move a window boundary.
            let mut later = results.split_off(results.len().min(RANK_WINDOW));
            // FTS 对短精确 token 有时会因分词/前缀规则漏掉直接命名的符号。
            // 补一轮大小写不敏感 exact name，避免 agent 搜一个函数名却看不到
            // 完全同名定义。
            let mut existing_ids = results
                .iter()
                .map(|result| result.node.id.clone())
                .collect::<HashSet<_>>();
            let max_fts_score = results
                .iter()
                .map(|result| result.score)
                .fold(f64::NEG_INFINITY, f64::max);
            for term in text.split_whitespace().filter(|term| term.len() >= 2) {
                let mut sql = "SELECT * FROM nodes WHERE name = ? COLLATE NOCASE".to_string();
                let mut params = vec![SqliteValue::from(term)];
                filters.append(&mut sql, &mut params);
                sql.push_str(" ORDER BY file_path, start_line, id LIMIT 20");
                let mut stmt = self.db.prepare(&sql)?;
                for row in stmt.all(SqliteParams::positional(params))? {
                    let node = row_to_node(&row)?;
                    if existing_ids.insert(node.id.clone()) {
                        results.push(SearchResult {
                            node,
                            score: max_fts_score,
                            highlights: None,
                        });
                    }
                }
            }

            // FTS 的 bm25 只知道文本匹配；这里叠加“节点类型、路径相关性、
            // 名称匹配度”，让返回顺序更接近代码导航场景。
            let scoring_query = text;
            for result in results.iter_mut().chain(&mut later) {
                result.score += kind_bonus(result.node.kind)
                    + score_path_relevance(
                        &result.node.file_path,
                        scoring_query,
                        Some(&self.project_name_tokens),
                    )
                    + name_match_bonus(&result.node.name, scoring_query);
            }
            let rank = |a: &SearchResult, b: &SearchResult| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| a.node.name.cmp(&b.node.name))
                    .then_with(|| a.node.file_path.cmp(&b.node.file_path))
                    .then_with(|| a.node.start_line.cmp(&b.node.start_line))
                    .then_with(|| a.node.id.cmp(&b.node.id))
            };
            results.sort_by(rank);
            for chunk in later.chunks_mut(RANK_WINDOW) {
                chunk.sort_by(rank);
            }
            results.extend(
                later
                    .into_iter()
                    .filter(|r| !existing_ids.contains(&r.node.id)),
            );
        }
        Ok(results.into_iter().skip(offset).take(limit).collect())
    }

    fn search_all_by_filters(
        &mut self,
        filters: &SearchFilters,
        limit: usize,
        offset: usize,
    ) -> SqliteResult<Vec<SearchResult>> {
        let mut sql = "SELECT * FROM nodes WHERE 1=1".to_string();
        let mut params = Vec::new();
        filters.append(&mut sql, &mut params);
        sql.push_str(" ORDER BY name, file_path, start_line, id LIMIT ? OFFSET ?");
        params.push(sql_limit(limit));
        params.push(sql_limit(offset));
        let mut stmt = self.db.prepare(&sql)?;
        stmt.all(SqliteParams::positional(params))?
            .into_iter()
            .map(|row| {
                Ok(SearchResult {
                    node: row_to_node(&row)?,
                    score: 1.0,
                    highlights: None,
                })
            })
            .collect()
    }

    fn search_nodes_fuzzy(
        &mut self,
        text: &str,
        filters: &SearchFilters,
        limit: usize,
    ) -> SqliteResult<Vec<SearchResult>> {
        // fuzzy 是最后兜底，候选来自 DISTINCT name；先按编辑距离缩小名字集合，
        // 再回表取节点，避免对 nodes 全表逐行算复杂得分。
        let lowered = text.to_lowercase();
        let max_dist = if lowered.len() <= 4 { 1 } else { 2 };
        let mut candidates = self
            .get_all_node_names()?
            .into_iter()
            .filter_map(|name| {
                let dist = bounded_edit_distance(&name.to_lowercase(), &lowered, max_dist);
                if dist <= max_dist {
                    Some((name, dist))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        candidates.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

        let followup_cap = limit.saturating_mul(2).max(50);
        let mut results = Vec::new();
        let mut seen = HashSet::new();
        for (name, dist) in candidates.into_iter().take(followup_cap) {
            if results.len() >= limit {
                break;
            }
            let mut sql = "SELECT * FROM nodes WHERE name = ?".to_string();
            let mut params = vec![SqliteValue::from(name)];
            filters.append(&mut sql, &mut params);
            sql.push_str(" ORDER BY file_path, start_line, id LIMIT ?");
            params.push(sql_limit(limit));
            let mut stmt = self.db.prepare(&sql)?;
            for row in stmt.all(SqliteParams::positional(params))? {
                let node = row_to_node(&row)?;
                if !seen.insert(node.id.clone()) {
                    continue;
                }
                results.push(SearchResult {
                    node,
                    score: 1.0 / (1.0 + dist as f64),
                    highlights: None,
                });
                if results.len() >= limit {
                    break;
                }
            }
        }
        Ok(results)
    }

    fn search_nodes_fts(
        &mut self,
        query: &str,
        filters: &SearchFilters,
        limit: usize,
    ) -> SqliteResult<Vec<SearchResult>> {
        // FTS5 语法对引号、运算符和冒号很敏感；先把用户输入降成安全的
        // 前缀 OR 查询，失败时返回空结果让 LIKE 路径接手。
        let fts_query = query
            .replace("::", " ")
            .chars()
            .map(|ch| if "'\"*():^".contains(ch) { ' ' } else { ch })
            .collect::<String>()
            .split_whitespace()
            .filter(|term| {
                !matches!(
                    term.to_ascii_uppercase().as_str(),
                    "AND" | "OR" | "NOT" | "NEAR"
                )
            })
            .map(|term| format!("\"{term}\"*"))
            .collect::<Vec<_>>()
            .join(" OR ");
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }

        let mut sql = r#"
      SELECT nodes.*, bm25(nodes_fts, 0, 20, 5, 1, 2) as score
      FROM nodes_fts
      JOIN nodes ON nodes_fts.id = nodes.id
      WHERE nodes_fts MATCH ?
    "#
        .to_string();
        let mut params = vec![SqliteValue::from(fts_query)];
        filters.append(&mut sql, &mut params);
        sql.push_str(" ORDER BY score, nodes.file_path, nodes.start_line, nodes.id LIMIT ?");
        params.push(sql_limit(limit));
        let mut stmt = self.db.prepare(&sql)?;
        match stmt.all(SqliteParams::positional(params)) {
            Ok(rows) => rows
                .into_iter()
                .map(|row| {
                    Ok(SearchResult {
                        node: row_to_node(&row)?,
                        score: row_value(&row, "score")
                            .ok()
                            .and_then(SqliteValue::as_f64)
                            .unwrap_or(0.0)
                            .abs(),
                        highlights: None,
                    })
                })
                .collect(),
            Err(_) => Ok(Vec::new()),
        }
    }

    fn search_nodes_like(
        &mut self,
        query: &str,
        filters: &SearchFilters,
        limit: usize,
    ) -> SqliteResult<Vec<SearchResult>> {
        // Code identifiers often contain underscores. Treat them and percent
        // signs literally, including in partial-name fallback searches.
        let mut sql = "SELECT nodes.*, CASE
          WHEN name = ?1 THEN 1.0
          WHEN instr(lower(name), lower(?1)) = 1 THEN 0.9
          WHEN instr(lower(name), lower(?1)) > 0 THEN 0.8
          ELSE 0.7 END AS score FROM nodes
          WHERE (instr(lower(name),lower(?1)) > 0 OR instr(lower(qualified_name),lower(?1)) > 0)"
            .to_string();
        let mut params = vec![SqliteValue::from(query)];
        filters.append(&mut sql, &mut params);
        sql.push_str(" ORDER BY score DESC, length(name), file_path, start_line, id LIMIT ?");
        params.push(sql_limit(limit));
        let mut stmt = self.db.prepare(&sql)?;
        stmt.all(SqliteParams::positional(params))?
            .into_iter()
            .map(|row| {
                Ok(SearchResult {
                    node: row_to_node(&row)?,
                    score: row_value(&row, "score")
                        .ok()
                        .and_then(SqliteValue::as_f64)
                        .unwrap_or(0.0),
                    highlights: None,
                })
            })
            .collect()
    }
}

fn sql_limit(value: usize) -> SqliteValue {
    SqliteValue::from(i64::try_from(value).unwrap_or(i64::MAX))
}

#[derive(Default)]
struct SearchFilters {
    sql: String,
    params: Vec<SqliteValue>,
}

impl SearchFilters {
    fn include_values(&mut self, column: &str, values: &[String]) -> SqliteResult<()> {
        self.sql.push_str(&format!(
            " AND nodes.{column} IN (SELECT value FROM json_each(?))"
        ));
        self.params.push(SqliteValue::from(
            serde_json::to_string(values).map_err(|err| db_error(err.to_string()))?,
        ));
        Ok(())
    }

    fn substring(
        &mut self,
        db: &mut dyn SqliteDatabase,
        column: &str,
        values: &[String],
        case_sensitive: bool,
    ) -> SqliteResult<()> {
        if values.is_empty() {
            return Ok(());
        }
        // SQLite lower() only folds ASCII. For case-bearing Unicode filters,
        // fold distinct values in Rust before applying the result window.
        if !case_sensitive
            && values.iter().any(|v| {
                v.chars()
                    .any(|c| !c.is_ascii() && (c.is_uppercase() || c.is_lowercase()))
            })
        {
            let needles: Vec<_> = values.iter().map(|v| v.to_lowercase()).collect();
            let mut candidates = db
                .prepare(&format!("SELECT DISTINCT {column} FROM nodes"))?
                .text_column(column)?;
            candidates.retain(|value| {
                let folded = value.to_lowercase();
                needles.iter().any(|needle| folded.contains(needle))
            });
            return self.include_values(column, &candidates);
        }
        self.sql.push_str(" AND (");
        for (i, value) in values.iter().enumerate() {
            if i > 0 {
                self.sql.push_str(" OR ");
            }
            if case_sensitive {
                self.sql.push_str(&format!("instr(nodes.{column}, ?) > 0"));
            } else {
                self.sql
                    .push_str(&format!("instr(lower(nodes.{column}), lower(?)) > 0"));
            }
            self.params.push(SqliteValue::from(value));
        }
        self.sql.push(')');
        Ok(())
    }

    fn append(&self, sql: &mut String, params: &mut Vec<SqliteValue>) {
        sql.push_str(&self.sql);
        params.extend_from_slice(&self.params);
    }
}

fn compile_patterns(patterns: Option<Vec<String>>) -> SqliteResult<Vec<regex::Regex>> {
    patterns
        .into_iter()
        .flatten()
        .map(|pattern| {
            crate::search::query_utils::glob_to_regex(&pattern)
                .map_err(|err| db_error(format!("invalid path pattern: {err}")))
        })
        .collect()
}
