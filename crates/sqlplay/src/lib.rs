//! The public SQL surface: which datasets a stranger may ask, and a first pass over their SQL.
//!
//! **Where the security actually is, and it is not here.** The nest opens DuckDB with external
//! access disabled, a directory restriction and a locked configuration, applies a function
//! allowlist as well as a denylist, strips comments before matching, and refuses unknown table
//! references. It was built to face the public. This screening is a cheap first pass so obvious
//! nonsense never crosses the network; where the two disagree, the nest wins.
//!
//! The screen does not trust its own parser either. sqlparser is not the engine that executes the
//! query, and the two read some bytes differently (E-prefixed strings, dollar quoting, backslashes),
//! so a lexical pre-screen, independent of sqlparser, fails closed on every construct where they
//! could disagree before the parser is consulted. See [`prescreen`].

pub mod named;

use kittiwake_types::NestId;
use sqlparser::ast::Statement;
use sqlparser::dialect::DuckDbDialect;
use sqlparser::parser::Parser;

/// One dataset a stranger may query. An explicit allowlist, not a passthrough: the origin fronts
/// several nests and some exist to serve a single panel, so proxying the lot because they share a
/// hostname is how a private dataset becomes public by accident.
#[derive(Debug, Clone, Copy)]
pub struct Dataset {
    pub id: &'static str,
    pub label: &'static str,
    pub nest: NestId,
    pub chain: &'static str,
    pub description: &'static str,
    /// A frozen archive rather than a live follower. The reader must be told, or a page showing an
    /// archive beside three live datasets invites someone to read old data as current.
    pub archival: bool,
    /// The query the playground offers first.
    pub sample: &'static str,
}

/// The default sample.
///
/// A sample that names a table is a sample that breaks the day that table is renamed, and the first
/// thing a visitor would see is an error on a page that works. `information_schema` cannot be
/// wrong, and listing the tables is the right first move in an unfamiliar dataset anyway.
pub const LIST_TABLES: &str =
    "SELECT table_name\nFROM information_schema.tables\nORDER BY table_name\nLIMIT 50";

/// The staking dataset's sample. `log_index` breaks `block_number` ties, so the 20 rows are the same
/// on every run; the release gate compares this answer exactly.
pub const STAKING_SAMPLE: &str = "SELECT block_number, serviceProvider, delegator, tokens\nFROM staking__tokens_delegated\nORDER BY block_number DESC, log_index DESC\nLIMIT 20";

pub const DATASETS: &[Dataset] = &[
    Dataset {
        id: "staking",
        label: "Horizon staking",
        nest: NestId::Alloc,
        chain: "Arbitrum One",
        description: "The delegation events from HorizonStaking, on the nest that indexes the whole protocol. The source behind the delegation feed on this dashboard.",
        archival: false,
        sample: STAKING_SAMPLE,
    },
    Dataset {
        id: "dips",
        label: "DIPS",
        nest: NestId::Dips,
        chain: "Arbitrum One",
        description: "Direct Indexer Payments: the Issuance Allocator, Recurring Agreement Manager and Recurring Collector. Nothing else indexes these three contracts.",
        archival: false,
        sample: LIST_TABLES,
    },
    Dataset {
        id: "gns",
        label: "GNS / developer activity",
        nest: NestId::Gns,
        chain: "Arbitrum One",
        description: "The GNS publication events behind the developer-activity chart.",
        archival: false,
        sample: LIST_TABLES,
    },
    Dataset {
        id: "legacy-flows",
        label: "Legacy GRT flows",
        nest: NestId::LegacyFlows,
        chain: "Arbitrum One",
        description: "Delegation across the Horizon and pre-Horizon staking contracts together. A frozen full-history archive, not a live follower: its data ends where the archive ends.",
        archival: true,
        sample: LIST_TABLES,
    },
];

pub fn find_dataset(id: &str) -> Option<&'static Dataset> {
    DATASETS.iter().find(|d| d.id == id)
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ScreenError {
    #[error("that is not valid SQL: {0}")]
    Unparseable(String),
    #[error("send one statement, not {0}")]
    NotOneStatement(usize),
    #[error("this surface is read-only; {0} is not a SELECT")]
    NotReadOnly(&'static str),
    /// Refused by the lexical pre-screen: a construct the parser and DuckDB might read differently.
    #[error("refused: {0}")]
    Refused(&'static str),
    /// Longer than [`MAX_QUERY_BYTES`]; refused before the parser, which recurses per operator.
    #[error(
        "that query is {len} bytes; the limit is {max}. Shorten it: select fewer columns, drop repeated terms, or filter in a WHERE"
    )]
    TooLong { len: usize, max: usize },
}

/// The longest query accepted, in bytes. The nest behind this surface caps `/sql` at the same
/// 16,384, so nothing legitimate is lost, and sqlparser's recursion stays well inside a 2 MiB
/// worker stack (a flat 100 KiB `1 + 1 + ...` overflowed it).
pub const MAX_QUERY_BYTES: usize = 16_384;

const E_STRING: &str = "E'..' escape strings are not accepted; write a plain 'string' instead";
const DOLLAR: &str = "dollar quoting and `$` are not accepted; use a plain 'string'";
const BACKSLASH: &str =
    "a backslash is not accepted in a query; use chr(92) for a literal backslash";
const NESTED_COMMENT: &str =
    "nested /* comments are not accepted; close the comment before opening another";
const UNTERMINATED: &str = "unterminated string, identifier or comment";
const CONTROL: &str = "control characters are not accepted in a query";

/// A lexical check that runs before, and independently of, the sqlparser parse. It fails closed.
///
/// It walks the bytes tracking only plain `'..'` strings, `".."` identifiers, `--` and `/* */`
/// comments, and rejects:
/// - an identifier character directly before a `'` (`E'..'`, and other prefixed forms);
/// - `$` anywhere outside a string, identifier or comment (dollar quoting, `$1` parameters);
/// - a backslash anywhere outside a comment, **including inside quotes**: reject-by-default, because
///   whether a backslash escapes depends on the engine and the parser; use `chr(92)`;
/// - a `;` followed by anything but whitespace and comments;
/// - a `/*` inside a block comment (engines differ on nesting), and control characters.
///
/// A `;`, `$` or `--` inside a plain quoted string or identifier is fine: with backslashes banned,
/// where a quote closes is the same for every reader.
pub fn prescreen(sql: &str) -> Result<(), ScreenError> {
    let b = sql.as_bytes();
    let mut i = 0;
    let mut ended = false; // saw a `;`: only whitespace and comments may follow
    while i < b.len() {
        let c = b[i];
        match c {
            b'\\' => return Err(ScreenError::Refused(BACKSLASH)),
            0..=8 | 11..=12 | 14..=31 | 127 => return Err(ScreenError::Refused(CONTROL)),
            b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' && b[i] != b'\r' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                loop {
                    match (b.get(i), b.get(i + 1)) {
                        (None, _) => return Err(ScreenError::Refused(UNTERMINATED)),
                        (Some(b'*'), Some(b'/')) => {
                            i += 2;
                            break;
                        }
                        (Some(b'/'), Some(b'*')) => {
                            return Err(ScreenError::Refused(NESTED_COMMENT));
                        }
                        _ => i += 1,
                    }
                }
            }
            // "send one statement, not 2": a lower bound, which is all the lexer knows.
            _ if ended => return Err(ScreenError::NotOneStatement(2)),
            b';' => {
                ended = true;
                i += 1;
            }
            b'$' => return Err(ScreenError::Refused(DOLLAR)),
            b'\'' | b'"' => {
                if c == b'\'' && i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_') {
                    return Err(ScreenError::Refused(E_STRING));
                }
                i += 1;
                loop {
                    match b.get(i) {
                        None => return Err(ScreenError::Refused(UNTERMINATED)),
                        Some(b'\\') => return Err(ScreenError::Refused(BACKSLASH)),
                        Some(&q) if q == c => {
                            if b.get(i + 1) == Some(&c) {
                                i += 2; // doubled quote
                            } else {
                                i += 1;
                                break;
                            }
                        }
                        Some(0..=8 | 11..=12 | 14..=31 | 127) => {
                            return Err(ScreenError::Refused(CONTROL));
                        }
                        _ => i += 1,
                    }
                }
            }
            _ => i += 1,
        }
    }
    Ok(())
}

/// Accept exactly one read-only statement. A `SELECT`, with or without CTEs, and nothing else.
/// [`prescreen`] runs first.
pub fn screen(sql: &str) -> Result<(), ScreenError> {
    if sql.len() > MAX_QUERY_BYTES {
        return Err(ScreenError::TooLong {
            len: sql.len(),
            max: MAX_QUERY_BYTES,
        });
    }
    prescreen(sql)?;
    let statements = Parser::parse_sql(&DuckDbDialect {}, sql)
        .map_err(|e| ScreenError::Unparseable(e.to_string()))?;

    if statements.len() != 1 {
        return Err(ScreenError::NotOneStatement(statements.len()));
    }

    match &statements[0] {
        Statement::Query(_) => Ok(()),
        other => Err(ScreenError::NotReadOnly(statement_kind(other))),
    }
}

fn statement_kind(s: &Statement) -> &'static str {
    match s {
        Statement::Insert(_) => "INSERT",
        Statement::Update { .. } => "UPDATE",
        Statement::Delete(_) => "DELETE",
        Statement::Drop { .. } => "DROP",
        Statement::Truncate { .. } => "TRUNCATE",
        Statement::AlterTable { .. } => "ALTER",
        Statement::Copy { .. } => "COPY",
        Statement::Grant { .. } => "GRANT",
        Statement::Set(_) => "SET",
        _ => "this",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_select_is_allowed() {
        assert!(screen("SELECT id, tokens FROM staking__tokens_delegated LIMIT 10").is_ok());
    }

    #[test]
    fn a_cte_is_still_a_select() {
        assert!(
            screen("WITH recent AS (SELECT * FROM staking__tokens_delegated LIMIT 5) SELECT * FROM recent")
                .is_ok()
        );
    }

    /// The portfolio statements fold positions with a DuckDB lambda; the generic dialect refused them,
    /// so a client checking Lodestar's answers (nuthatch's `verify`) could not ask for them.
    #[test]
    fn a_duckdb_lambda_is_a_select_too() {
        let sql = "SELECT list_reduce(list_prepend({'shares': 0.0::DOUBLE}, list({'shares': CAST(sh AS DOUBLE)})), \
                   lambda acc, e: {'shares': acc.shares + e.shares}) AS folded \
                   FROM (SELECT 1 AS sh)";
        assert_eq!(screen(sql), Ok(()));
    }

    #[test]
    fn writes_are_refused() {
        for sql in [
            "DELETE FROM staking__tokens_delegated",
            "UPDATE staking__tokens_delegated SET tokens = 0",
            "INSERT INTO staking__tokens_delegated VALUES (1)",
            "DROP TABLE staking__tokens_delegated",
        ] {
            assert!(
                matches!(screen(sql), Err(ScreenError::NotReadOnly(_))),
                "{sql} was allowed"
            );
        }
    }

    /// The classic: a harmless SELECT with something appended after the semicolon.
    #[test]
    fn a_second_statement_is_refused_even_when_the_first_is_innocent() {
        let err = screen("SELECT 1; DROP TABLE staking__tokens_delegated").unwrap_err();
        assert_eq!(err, ScreenError::NotOneStatement(2));
    }

    #[test]
    fn nonsense_is_refused_before_it_crosses_the_network() {
        assert!(matches!(
            screen("not sql at all"),
            Err(ScreenError::Unparseable(_))
        ));
    }

    #[test]
    fn every_advertised_dataset_resolves_to_a_nest() {
        // Not a count. This was `assert_eq!(DATASETS.len(), 5)`, which says nothing about whether
        // the list is right and has to be edited every time it changes - which is how an
        // assertion stops being read. What it guards is that the list is not empty, so the loop
        // below cannot pass vacuously.
        assert!(!DATASETS.is_empty());
        for d in DATASETS {
            assert!(find_dataset(d.id).is_some());
            assert_eq!(d.archival, d.nest.is_archival(), "{}", d.id);
        }
    }

    /// **A dataset offered is a promise that it answers.**
    ///
    /// `dips-sepolia` was advertised with a description of the lifecycle events it carried, and
    /// the nest behind it had been retired upstream: picking it and running its own sample query
    /// returned 502. The page surfaced that rather than an empty table, so it was honest and
    /// useless, which is the worse half of a catalogue's job done well.
    ///
    /// Named here rather than left as an absence, so putting it back is a decision somebody makes
    /// on purpose after checking the nest answers again.
    #[test]
    fn the_retired_sepolia_nest_is_not_advertised() {
        assert!(
            !DATASETS.iter().any(|d| d.nest == NestId::DipsSepolia),
            "dips-sepolia answers HTTP 410; advertise it again only once it does not"
        );
    }

    /// The bytes sqlparser reads as one query. DuckDB reads `E'\\''` as an escape string and the
    /// `;` after it as a statement boundary; the parser and the engine disagree, so the screen
    /// must not hang its verdict on the parser alone.
    const E_STRING_PAYLOAD: &str = "SELECT E'\\'' ; COPY (SELECT 1) TO ''/tmp/x'' --'";

    #[test]
    fn an_escape_string_payload_is_refused() {
        assert!(screen(E_STRING_PAYLOAD).is_err(), "{E_STRING_PAYLOAD}");
    }

    /// Every one of these must be refused. Each is a construct where sqlparser and DuckDB can read
    /// the same bytes as a different number of statements.
    const REJECTED: &[&str] = &[
        E_STRING_PAYLOAD,
        "SELECT E'a'",
        "SELECT e'a'",
        "SELECT E'\\x41'",
        "SELECT 1 WHERE x = E'\\''; DROP TABLE t",
        "SELECT $$a$$",
        "SELECT $tag$ ; COPY t TO 'x' $tag$",
        "SELECT $1",
        "SELECT 'a\\'; COPY (SELECT 1) TO '/tmp/x' --'",
        "SELECT 'a\\b'",
        "SELECT \"a\\b\" FROM t",
        "SELECT 1 \\ 2",
        "SELECT 1; COPY (SELECT 1) TO '/tmp/x'",
        "SELECT 1;;",
        "SELECT 1; SELECT 2",
        "SELECT 1; /* c */ SELECT 2",
        "SELECT 1 /* a /* b */ c */",
        "SELECT 1 /* unterminated",
        "SELECT 'unterminated",
        "SELECT 1\0; SELECT 2",
        "SELECT x'41'",
    ];

    /// Ordinary queries must keep passing, including ones that mention `;` or `--` as data.
    const ACCEPTED: &[&str] = &[
        "SELECT 1",
        "SELECT 1;",
        "SELECT 1 ;  \n\t ",
        "SELECT 1; -- done",
        "SELECT 1; /* done */ ",
        "SELECT ';' AS semi",
        "SELECT 'a;b; COPY t TO x' AS s",
        "SELECT 'it''s' AS s",
        "SELECT '$$' AS s, '-- not a comment' AS t, '/* nor this */' AS u",
        "SELECT \"odd;name\", \"we\"\"ird $col\" FROM t",
        "SELECT 1 -- a comment; with a semicolon\n, 2",
        "SELECT /* inline; comment */ 1",
        "SELECT 1 /* it's */",
        "WITH r AS (SELECT 1 AS a) SELECT a FROM r",
        "SELECT a || 'x' || b FROM t WHERE c = 'e'",
        "SELECT chr(92) AS backslash",
    ];

    #[test]
    fn the_prescreen_refuses_every_listed_construct() {
        for q in REJECTED {
            assert!(screen(q).is_err(), "should be refused: {q:?}");
        }
    }

    #[test]
    fn the_prescreen_keeps_ordinary_queries_working() {
        for q in ACCEPTED {
            assert_eq!(screen(q), Ok(()), "should pass: {q:?}");
        }
    }

    #[test]
    fn a_refusal_says_what_to_change() {
        let msg = screen("SELECT 'a\\b'").unwrap_err().to_string();
        assert!(msg.contains("chr(92)"), "{msg}");
        let msg = screen("SELECT E'a'").unwrap_err().to_string();
        assert!(msg.contains("plain 'string'"), "{msg}");
    }

    /// A flat `SELECT 1 + 1 + ...` padded to exactly `len` bytes.
    fn flat(len: usize) -> String {
        let mut sql = String::from("SELECT 1");
        while sql.len() + 4 <= len {
            sql.push_str(" + 1");
        }
        while sql.len() < len {
            sql.push(' ');
        }
        sql
    }

    #[test]
    fn a_query_at_the_cap_passes_the_length_check() {
        let sql = flat(MAX_QUERY_BYTES);
        assert_eq!(sql.len(), MAX_QUERY_BYTES);
        assert!(!matches!(screen(&sql), Err(ScreenError::TooLong { .. })));
    }

    #[test]
    fn one_byte_over_the_cap_is_refused_with_the_limit() {
        let sql = flat(MAX_QUERY_BYTES + 1);
        let err = screen(&sql).unwrap_err();
        assert_eq!(
            err,
            ScreenError::TooLong {
                len: MAX_QUERY_BYTES + 1,
                max: MAX_QUERY_BYTES
            }
        );
        let msg = err.to_string();
        assert!(msg.contains("16384") && msg.contains("Shorten"), "{msg}");
    }

    /// Measured on main: a flat `1 + 1 + ...` of 100 KiB aborted the process on a 2 MiB stack
    /// (debug build; 64 KiB survived). The refusal must come before the parser sees it.
    #[test]
    fn the_overflow_payload_is_refused_before_the_parser_on_a_small_stack() {
        for len in [100 * 1024, 200 * 1024, 2 * 1024 * 1024] {
            let sql = flat(len);
            let result = std::thread::Builder::new()
                .stack_size(2 << 20)
                .spawn(move || screen(&sql))
                .unwrap()
                .join()
                .expect("screen overflowed the stack");
            assert!(matches!(result, Err(ScreenError::TooLong { .. })));
        }
    }

    #[test]
    fn a_query_at_the_cap_parses_on_a_small_stack() {
        let sql = flat(MAX_QUERY_BYTES);
        let result = std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || screen(&sql))
            .unwrap()
            .join()
            .expect("screen overflowed the stack");
        assert_eq!(result, Ok(()));
    }
}
