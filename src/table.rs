// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Bounded RFC-4180 CSV / TSV parser for tabular Quick Look previews.

pub const MAX_TABLE_ROWS: usize = 250;
pub const MAX_TABLE_COLS: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedTable {
    pub delimiter: u8,
    pub delimiter_label: &'static str,
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub numeric_cols: Vec<bool>,
    pub total_rows: usize,
    pub total_cols: usize,
    pub truncated: bool,
}

fn detect_delimiter(input: &str, force_tab: bool) -> (u8, &'static str) {
    if force_tab {
        return (b'\t', "TSV");
    }
    let sample: Vec<&str> = input.lines().filter(|l| !l.trim().is_empty()).take(5).collect();
    if sample.is_empty() {
        return (b',', "CSV");
    }
    let candidates: &[(u8, &'static str)] = &[(b',', "CSV"), (b'\t', "TSV"), (b';', "CSV")];
    let mut best = (b',', "CSV");
    let mut best_score = 0usize;
    for &(delim, label) in candidates {
        let counts: Vec<usize> = sample
            .iter()
            .map(|line| count_unquoted(line, delim as char))
            .collect();
        let first = counts[0];
        if first == 0 {
            continue;
        }
        let consistent = counts.iter().filter(|&&c| c == first).count();
        let score = first * 10 + consistent * 25;
        if score > best_score {
            best_score = score;
            best = (delim, label);
        }
    }
    best
}

fn count_unquoted(line: &str, delim: char) -> usize {
    let mut in_quotes = false;
    let mut count = 0usize;
    for ch in line.chars() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if !in_quotes && ch == delim {
            count += 1;
        }
    }
    count
}

struct StreamedRecords {
    kept: Vec<Vec<String>>,
    total_records: usize,
    raw_max_cols: usize,
}

/// Streams RFC-4180 CSV/TSV records while bounding memory strictly to
/// `(MAX_TABLE_ROWS + 1)` stored records and `MAX_TABLE_COLS` stored cells per
/// row, still counting exact total rows and max columns for the footer badge.
fn parse_records_bounded(input: &str, delim: char) -> StreamedRecords {
    let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
    let max_kept_records = MAX_TABLE_ROWS + 1; // 1 header + MAX_TABLE_ROWS data rows
    let mut kept: Vec<Vec<String>> = Vec::new();
    let mut total_records = 0usize;
    let mut raw_max_cols = 0usize;

    let mut row: Vec<String> = Vec::new();
    let mut row_cols = 0usize;
    let mut row_has_nonempty = false;
    let mut field = String::new();
    let mut field_nonempty = false;
    let mut chars = stripped.chars().peekable();
    let mut in_quotes = false;

    let flush_field = |row: &mut Vec<String>,
                       row_cols: &mut usize,
                       row_has_nonempty: &mut bool,
                       field: &mut String,
                       field_nonempty: &mut bool,
                       keeping_row: bool| {
        if *field_nonempty {
            *row_has_nonempty = true;
        }
        if keeping_row && row.len() < MAX_TABLE_COLS {
            row.push(std::mem::take(field));
        } else {
            field.clear();
        }
        *row_cols += 1;
        *field_nonempty = false;
    };

    let finish_row = |kept: &mut Vec<Vec<String>>,
                      total_records: &mut usize,
                      raw_max_cols: &mut usize,
                      row: &mut Vec<String>,
                      row_cols: &mut usize,
                      row_has_nonempty: &mut bool| {
        let is_blank = *row_cols == 1 && !*row_has_nonempty;
        if !is_blank && *row_cols > 0 {
            *total_records += 1;
            *raw_max_cols = (*raw_max_cols).max(*row_cols);
            if kept.len() < max_kept_records {
                kept.push(std::mem::take(row));
            } else {
                row.clear();
            }
        } else {
            row.clear();
        }
        *row_cols = 0;
        *row_has_nonempty = false;
    };

    while let Some(ch) = chars.next() {
        let keeping_row = total_records < max_kept_records;
        let keeping_cell = keeping_row && row.len() < MAX_TABLE_COLS;
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    if keeping_cell {
                        field.push('"');
                    }
                    field_nonempty = true;
                } else {
                    in_quotes = false;
                }
            } else {
                if keeping_cell {
                    field.push(ch);
                }
                field_nonempty = true;
            }
        } else if ch == '"' && !field_nonempty {
            in_quotes = true;
        } else if ch == delim {
            flush_field(
                &mut row,
                &mut row_cols,
                &mut row_has_nonempty,
                &mut field,
                &mut field_nonempty,
                keeping_row,
            );
        } else if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            flush_field(
                &mut row,
                &mut row_cols,
                &mut row_has_nonempty,
                &mut field,
                &mut field_nonempty,
                keeping_row,
            );
            finish_row(
                &mut kept,
                &mut total_records,
                &mut raw_max_cols,
                &mut row,
                &mut row_cols,
                &mut row_has_nonempty,
            );
        } else if ch == '\n' {
            flush_field(
                &mut row,
                &mut row_cols,
                &mut row_has_nonempty,
                &mut field,
                &mut field_nonempty,
                keeping_row,
            );
            finish_row(
                &mut kept,
                &mut total_records,
                &mut raw_max_cols,
                &mut row,
                &mut row_cols,
                &mut row_has_nonempty,
            );
        } else {
            if keeping_cell {
                field.push(ch);
            }
            field_nonempty = true;
        }
    }

    if field_nonempty || row_cols > 0 {
        let keeping_row = total_records < max_kept_records;
        flush_field(
            &mut row,
            &mut row_cols,
            &mut row_has_nonempty,
            &mut field,
            &mut field_nonempty,
            keeping_row,
        );
        finish_row(
            &mut kept,
            &mut total_records,
            &mut raw_max_cols,
            &mut row,
            &mut row_cols,
            &mut row_has_nonempty,
        );
    }

    StreamedRecords {
        kept,
        total_records,
        raw_max_cols,
    }
}

fn looks_numeric(cell: &str) -> bool {
    let t = cell
        .trim()
        .trim_start_matches(['$', '€', '£', '¥', '+', '-'])
        .trim_end_matches('%');
    if t.is_empty() {
        return false;
    }
    let clean: String = t.chars().filter(|&c| c != ',' && c != '_').collect();
    clean.parse::<f64>().is_ok()
}

/// Parses CSV / TSV text into a bounded structured table with numeric column hints.
pub fn parse_delimited_table(input: &str, force_tab: bool) -> Option<ParsedTable> {
    let (delimiter, delimiter_label) = detect_delimiter(input, force_tab);
    let streamed = parse_records_bounded(input, delimiter as char);
    if streamed.kept.is_empty() || streamed.raw_max_cols == 0 {
        return None;
    }

    let raw_max_cols = streamed.raw_max_cols;
    let col_truncated = raw_max_cols > MAX_TABLE_COLS;
    let cols = raw_max_cols.min(MAX_TABLE_COLS);

    let mut records = streamed.kept;
    let mut headers = records.remove(0);
    headers.truncate(cols);
    while headers.len() < cols {
        headers.push(format!("Col {}", headers.len() + 1));
    }

    let total_rows = streamed.total_records.saturating_sub(1);
    let row_truncated = total_rows > MAX_TABLE_ROWS;
    records.truncate(MAX_TABLE_ROWS);
    for r in &mut records {
        r.truncate(cols);
        while r.len() < cols {
            r.push(String::new());
        }
    }

    let mut numeric_cols = vec![false; cols];
    for (c, is_num) in numeric_cols.iter_mut().enumerate() {
        let mut non_empty = 0usize;
        let mut numeric = 0usize;
        for r in &records {
            let cell = r[c].trim();
            if !cell.is_empty() {
                non_empty += 1;
                if looks_numeric(cell) {
                    numeric += 1;
                }
            }
        }
        *is_num = non_empty > 0 && numeric * 5 >= non_empty * 4;
    }

    Some(ParsedTable {
        delimiter,
        delimiter_label,
        headers,
        rows: records,
        numeric_cols,
        total_rows,
        total_cols: raw_max_cols,
        truncated: row_truncated || col_truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rfc4180_quoted_csv_with_numeric_column_detection() {
        let csv = "Name,Price,Notes\n\"Widget, Pro\",19.99,\"Quoted \"\"text\"\"\"\nGadget,4.50,Simple\n";
        let tbl = parse_delimited_table(csv, false).expect("valid CSV must parse");
        assert_eq!(tbl.delimiter, b',');
        assert_eq!(tbl.headers, vec!["Name", "Price", "Notes"]);
        assert_eq!(tbl.rows.len(), 2);
        assert_eq!(tbl.rows[0], vec!["Widget, Pro", "19.99", "Quoted \"text\""]);
        assert_eq!(tbl.rows[1], vec!["Gadget", "4.50", "Simple"]);
        assert_eq!(tbl.numeric_cols, vec![false, true, false]);
        assert!(!tbl.truncated);
    }

    #[test]
    fn supports_tsv_and_semicolon_csv_and_enforces_row_cap() {
        let tsv = "ID\tMetric\tValue\n1\tFPS\t60\n2\tLatency\t16.7\n";
        let tbl = parse_delimited_table(tsv, true).expect("TSV must parse");
        assert_eq!(tbl.delimiter, b'\t');
        assert_eq!(tbl.delimiter_label, "TSV");
        assert_eq!(tbl.numeric_cols, vec![true, false, true]);

        let semi = "A;B;C\n1;2;3\n";
        let stbl = parse_delimited_table(semi, false).expect("semicolon CSV must parse");
        assert_eq!(stbl.delimiter, b';');

        let mut big = String::from("k,v\n");
        for i in 0..300 {
            big.push_str(&format!("row{i},{i}\n"));
            if i >= 260 {
                big.push('\n');
            }
        }
        let capped = parse_delimited_table(&big, false).expect("capped CSV");
        assert_eq!(capped.rows.len(), MAX_TABLE_ROWS);
        assert!(capped.truncated);
        assert_eq!(capped.total_rows, 300);
    }
}
