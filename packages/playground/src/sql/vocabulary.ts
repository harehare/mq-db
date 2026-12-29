const words = (text: string) => text.trim().split(/\s+/);

export const KEYWORDS = words(`
  SELECT FROM WHERE GROUP BY HAVING ORDER ASC DESC LIMIT OFFSET JOIN LEFT RIGHT FULL INNER OUTER
  CROSS ON USING AS AND OR NOT IN IS NULL LIKE ILIKE BETWEEN EXISTS CASE WHEN THEN ELSE END
  DISTINCT UNION INTERSECT EXCEPT ALL WITH RECURSIVE OVER PARTITION INSERT INTO VALUES UPDATE SET
  DELETE CREATE TABLE VIEW INDEX DROP ALTER ADD COLUMN PRIMARY KEY UNIQUE DEFAULT BEGIN COMMIT
  ROLLBACK SAVEPOINT RELEASE EXPLAIN ANALYZE SHOW TABLES INDEXES
`);

export const FUNCTIONS = words(`
  count sum min max avg median mode any_value max_by min_by percentile_cont percentile_disc count_if
  group_concat string_agg array_agg json_agg json_object_agg stddev variance bool_and bool_or
  match score bm25 highlight snippet mq under
  lower upper length trim ltrim rtrim concat concat_ws replace left right lpad rpad reverse repeat
  initcap instr strpos split_part string_to_array word_count contains levenshtein starts_with
  ends_with regexp_like regexp_replace regexp_extract regexp_count slugify basename dirname
  url_encode url_decode format translate sha256 md5 hex unhex
  abs round ceil floor trunc mod power sqrt sign exp ln log log2 log10 greatest least random
  coalesce ifnull nullif typeof iif
  now current_timestamp current_date current_time date time datetime date_trunc date_diff date_add
  date_sub date_part strftime to_char make_date year month day hour minute second julianday
  unixepoch from_unixtime to_timestamp
  json json_array json_object json_extract json_valid json_type json_keys json_set json_remove
  json_patch json_array_length array_length array_contains array_distinct array_sort
  cosine_similarity dot_product l2_distance
`);

export const BLOCK_TYPES = words(`
  heading paragraph code list blockquote table_cell table_row table_align yaml toml html
  horizontal_rule math definition footnote
`);
