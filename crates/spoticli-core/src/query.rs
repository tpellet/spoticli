use crate::error::{ErrorCode, Result, SpotiError};
use crate::model::{AudioFeatures, OccurrenceRow};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Predicate {
    FreeText(String),
    TextField {
        field: String,
        value: String,
    },
    InSource(String),
    Kind(String),
    NumericCompare {
        field: String,
        op: CompareOp,
        value: f64,
    },
    NumericRange {
        field: String,
        low: f64,
        high: f64,
    },
    DateCompare {
        field: String,
        op: CompareOp,
        iso: String,
    },
    BoolFlag {
        field: String,
        expected: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    MatchAll,
    Pred(Predicate),
    Not(Box<Self>),
    And(Vec<Self>),
    Or(Vec<Self>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalTri {
    True,
    False,
    Unknown,
}

impl EvalTri {
    pub const fn is_true(self) -> bool {
        matches!(self, Self::True)
    }

    #[must_use]
    pub const fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }

    #[must_use]
    pub const fn and(self, rhs: Self) -> Self {
        match (self, rhs) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            _ => Self::Unknown,
        }
    }

    #[must_use]
    pub const fn or(self, rhs: Self) -> Self {
        match (self, rhs) {
            (Self::True, _) | (_, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    LParen,
    RParen,
    Or,
    Not,
    Atom(String),
}

fn tokenize(input: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();

    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        match ch {
            '(' => {
                chars.next();
                tokens.push(Token::LParen);
            }
            ')' => {
                chars.next();
                tokens.push(Token::RParen);
            }
            '|' => {
                chars.next();
                tokens.push(Token::Or);
            }
            '-' => {
                chars.next();
                if chars
                    .peek()
                    .is_some_and(|c| !c.is_whitespace() && *c != ')')
                {
                    tokens.push(Token::Not);
                } else {
                    tokens.push(Token::Atom("-".to_owned()));
                }
            }
            _ => {
                let mut buf = String::new();
                let mut in_quotes = false;
                while let Some(&c) = chars.peek() {
                    if c == '"' {
                        in_quotes = !in_quotes;
                        chars.next();
                        continue;
                    }
                    if !in_quotes && (c.is_whitespace() || matches!(c, '(' | ')' | '|')) {
                        break;
                    }
                    buf.push(c);
                    chars.next();
                }
                if in_quotes {
                    return Err(SpotiError::new(
                        ErrorCode::EBadArg,
                        "unterminated double quote in query expression",
                    )
                    .with_fix("close the matching '\"' around multi-word field values")
                    .with_examples(vec![
                        r#"artist:"Massive Attack""#.to_owned(),
                        r#"title:"Teardrop" bpm:70..90"#.to_owned(),
                    ]));
                }
                if buf.eq_ignore_ascii_case("or") {
                    tokens.push(Token::Or);
                } else if buf.eq_ignore_ascii_case("not") {
                    tokens.push(Token::Not);
                } else if !buf.eq_ignore_ascii_case("and") && !buf.is_empty() {
                    tokens.push(Token::Atom(buf));
                }
            }
        }
    }
    Ok(tokens)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos).cloned();
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn parse_or(&mut self) -> Result<Expr> {
        let mut branches = vec![self.parse_and()?];
        while matches!(self.peek(), Some(Token::Or)) {
            self.next();
            branches.push(self.parse_and()?);
        }
        if branches.len() == 1 {
            Ok(branches.remove(0))
        } else {
            Ok(Expr::Or(branches))
        }
    }

    fn parse_and(&mut self) -> Result<Expr> {
        let mut terms = Vec::new();
        while let Some(tok) = self.peek() {
            if matches!(tok, Token::RParen | Token::Or) {
                break;
            }
            terms.push(self.parse_unary()?);
        }
        if terms.is_empty() {
            return Err(SpotiError::new(
                ErrorCode::EBadArg,
                "expected query term before operator or closing parenthesis",
            )
            .with_fix("place a term or predicate on both sides of `|` / `or` and inside `( ... )`")
            .with_examples(vec![
                "(tag:trip-hop | tag:house) bpm:70..90".to_owned(),
                r#"artist:"Massive Attack" -liked:true"#.to_owned(),
            ]));
        }
        if terms.len() == 1 {
            Ok(terms.remove(0))
        } else {
            Ok(Expr::And(terms))
        }
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        if matches!(self.peek(), Some(Token::Not)) {
            self.next();
            let inner = self.parse_unary()?;
            return Ok(Expr::Not(Box::new(inner)));
        }
        if matches!(self.peek(), Some(Token::LParen)) {
            self.next();
            let expr = self.parse_or()?;
            if !matches!(self.next(), Some(Token::RParen)) {
                return Err(SpotiError::new(
                    ErrorCode::EBadArg,
                    "missing closing ')' in query expression",
                )
                .with_fix("close every '(' with a matching ')'")
                .with_examples(vec![
                    "(tag:trip-hop | tag:house) year>=1995".to_owned(),
                    "-(liked:true | plays>10)".to_owned(),
                ]));
            }
            return Ok(expr);
        }
        match self.next() {
            Some(Token::Atom(atom)) => Ok(Expr::Pred(parse_atom(&atom)?)),
            _ => Err(
                SpotiError::new(ErrorCode::EBadArg, "unexpected query token")
                    .with_fix("provide a valid field predicate or search term after `-` or `not`")
                    .with_examples(vec![
                        "-liked:true tag:ambient".to_owned(),
                        "not (year<1990 | plays=0)".to_owned(),
                    ]),
            ),
        }
    }
}

fn split_op(atom: &str) -> Option<(&str, CompareOp, &str)> {
    for (sym, op) in [
        (">=", CompareOp::Ge),
        ("<=", CompareOp::Le),
        ("!=", CompareOp::Ne),
        ("=", CompareOp::Eq),
        (">", CompareOp::Gt),
        ("<", CompareOp::Lt),
    ] {
        if let Some((lhs, rhs)) = atom.split_once(sym)
            && !lhs.is_empty()
            && !rhs.is_empty()
        {
            return Some((lhs.trim_end_matches(':'), op, rhs));
        }
    }
    if let Some((lhs, rhs)) = atom.split_once(':') {
        for (sym, op) in [
            (">=", CompareOp::Ge),
            ("<=", CompareOp::Le),
            ("!=", CompareOp::Ne),
            (">", CompareOp::Gt),
            ("<", CompareOp::Lt),
        ] {
            if let Some(rest) = rhs.strip_prefix(sym) {
                return Some((lhs, op, rest));
            }
        }
    }
    None
}

fn parse_bool_flag(field: &str, rhs: &str) -> Result<bool> {
    match rhs.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(SpotiError::new(
            ErrorCode::EBadArg,
            format!("boolean field `{field}` expects true|false, got `{rhs}`"),
        )
        .with_fix(format!(
            "use `{field}:true` or `{field}:false` (aliases: 1/0, yes/no)"
        ))
        .with_examples(vec![format!("{field}:true"), format!("{field}:false")])),
    }
}

fn parse_finite_f64(raw: &str) -> Option<f64> {
    raw.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn extra_feature(field: &str) -> bool {
    matches!(field, "danceability" | "instrumentalness" | "acousticness")
}

fn numeric_field(field: &str) -> bool {
    extra_feature(field)
        || matches!(
            field,
            "year" | "bpm" | "tempo" | "energy" | "valence" | "plays" | "skip_rate" | "n_pl"
        )
}

fn parse_atom(atom: &str) -> Result<Predicate> {
    if let Some((field, rhs)) = atom.split_once(':') {
        let lower = field.to_ascii_lowercase();
        if lower == "in" {
            return Ok(Predicate::InSource(rhs.to_owned()));
        }
        if lower == "kind" {
            return Ok(Predicate::Kind(rhs.to_ascii_lowercase()));
        }
        if matches!(lower.as_str(), "playable" | "unique" | "liked" | "local") {
            let val = parse_bool_flag(&lower, rhs)?;
            return Ok(Predicate::BoolFlag {
                field: lower,
                expected: val,
            });
        }
        if let Some((lo_s, hi_s)) = rhs.split_once("..") {
            let low = parse_finite_f64(lo_s).ok_or_else(|| {
                SpotiError::new(
                    ErrorCode::EBadArg,
                    format!("invalid range lower bound `{lo_s}` in `{atom}`"),
                )
                .with_fix(format!(
                    "use numeric bounds around `..`, e.g. `{lower}:<min>..<max>`"
                ))
                .with_examples(vec![
                    "bpm:120..130".to_owned(),
                    "year:1990..1999".to_owned(),
                ])
            })?;
            let high = parse_finite_f64(hi_s).ok_or_else(|| {
                SpotiError::new(
                    ErrorCode::EBadArg,
                    format!("invalid range upper bound `{hi_s}` in `{atom}`"),
                )
                .with_fix(format!(
                    "use numeric bounds around `..`, e.g. `{lower}:<min>..<max>`"
                ))
                .with_examples(vec![
                    "bpm:120..130".to_owned(),
                    "energy:0.4..0.8".to_owned(),
                ])
            })?;
            return Ok(Predicate::NumericRange {
                field: lower,
                low,
                high,
            });
        }
    }

    if let Some((field, op, rhs)) = split_op(atom) {
        let lower = field.to_ascii_lowercase();
        if lower == "added" {
            return Ok(Predicate::DateCompare {
                field: lower,
                op,
                iso: rhs.to_owned(),
            });
        }
        if numeric_field(&lower) {
            let val = parse_finite_f64(rhs).ok_or_else(|| {
                SpotiError::new(
                    ErrorCode::EBadArg,
                    format!("numeric field `{lower}` expects a number, got `{rhs}`"),
                )
                .with_fix(format!(
                    "pass a numeric literal with `{lower}`, e.g. `{lower}>=100` or `{lower}:100..130`"
                ))
                .with_examples(vec![
                    "bpm>=120".to_owned(),
                    "year>=2000".to_owned(),
                    "energy>0.5".to_owned(),
                ])
            })?;
            return Ok(Predicate::NumericCompare {
                field: lower,
                op,
                value: val,
            });
        }
        if matches!(lower.as_str(), "playable" | "unique" | "liked" | "local")
            && op == CompareOp::Eq
        {
            let expected = parse_bool_flag(&lower, rhs)?;
            return Ok(Predicate::BoolFlag {
                field: lower,
                expected,
            });
        }
    }

    if let Some((field, rhs)) = atom.split_once(':') {
        let lower = field.to_ascii_lowercase();
        if numeric_field(&lower) {
            let val = parse_finite_f64(rhs).ok_or_else(|| {
                SpotiError::new(
                    ErrorCode::EBadArg,
                    format!("expected finite number for {lower}"),
                )
            })?;
            return Ok(Predicate::NumericCompare {
                field: lower,
                op: CompareOp::Eq,
                value: val,
            });
        }
        if matches!(
            lower.as_str(),
            "artist" | "title" | "album" | "tag" | "isrc"
        ) {
            return Ok(Predicate::TextField {
                field: lower,
                value: rhs.to_ascii_lowercase(),
            });
        }
    }

    Ok(Predicate::FreeText(atom.to_ascii_lowercase()))
}

pub fn parse_query(raw: &str) -> Result<Expr> {
    if raw.trim().is_empty() {
        return Ok(Expr::MatchAll);
    }
    let tokens = tokenize(raw)?;
    if tokens.is_empty() {
        return Ok(Expr::MatchAll);
    }
    let mut parser = Parser { tokens, pos: 0 };
    let expr = parser.parse_or()?;
    if parser.pos < parser.tokens.len() {
        return Err(
            SpotiError::new(ErrorCode::EBadArg, "trailing tokens in query expression")
                .with_fix("check for an unmatched ')' or stray operator in the query")
                .with_examples(vec![
                    "(tag:trip-hop | tag:house) bpm:70..90".to_owned(),
                    r#"artist:"Massive Attack" year>=1998"#.to_owned(),
                ]),
        );
    }
    Ok(expr)
}

fn eval_cmp(lhs: f64, op: CompareOp, rhs: f64) -> EvalTri {
    let ok = match op {
        CompareOp::Eq => (lhs - rhs).abs() < 1e-6,
        CompareOp::Ne => (lhs - rhs).abs() >= 1e-6,
        CompareOp::Lt => lhs < rhs,
        CompareOp::Le => lhs <= rhs,
        CompareOp::Gt => lhs > rhs,
        CompareOp::Ge => lhs >= rhs,
    };
    if ok { EvalTri::True } else { EvalTri::False }
}

impl Expr {
    pub fn needs_audio_features(&self) -> bool {
        match self {
            Self::Pred(
                Predicate::NumericCompare { field, .. } | Predicate::NumericRange { field, .. },
            ) => extra_feature(field),
            Self::And(items) | Self::Or(items) => items.iter().any(Self::needs_audio_features),
            Self::Not(inner) => inner.needs_audio_features(),
            _ => false,
        }
    }

    pub fn evaluate<F>(&self, row: &OccurrenceRow, in_source: &F) -> EvalTri
    where
        F: Fn(&OccurrenceRow, &str) -> EvalTri,
    {
        self.evaluate_with_audio(row, in_source, None)
    }

    pub fn evaluate_with_audio<F>(
        &self,
        row: &OccurrenceRow,
        in_source: &F,
        audio: Option<&AudioFeatures>,
    ) -> EvalTri
    where
        F: Fn(&OccurrenceRow, &str) -> EvalTri,
    {
        match self {
            Self::MatchAll => EvalTri::True,
            Self::Not(inner) => inner.evaluate_with_audio(row, in_source, audio).not(),
            Self::And(items) => items.iter().fold(EvalTri::True, |acc, item| {
                acc.and(item.evaluate_with_audio(row, in_source, audio))
            }),
            Self::Or(items) => items.iter().fold(EvalTri::False, |acc, item| {
                acc.or(item.evaluate_with_audio(row, in_source, audio))
            }),
            Self::Pred(pred) => eval_pred(pred, row, in_source, audio),
        }
    }
}

fn eval_pred<F>(
    pred: &Predicate,
    row: &OccurrenceRow,
    in_source: &F,
    audio: Option<&AudioFeatures>,
) -> EvalTri
where
    F: Fn(&OccurrenceRow, &str) -> EvalTri,
{
    match pred {
        Predicate::FreeText(needle) => {
            let matched = row.title.to_ascii_lowercase().contains(needle)
                || row.artist.to_ascii_lowercase().contains(needle)
                || row.album.to_ascii_lowercase().contains(needle)
                || row
                    .tags
                    .iter()
                    .any(|t| t.to_ascii_lowercase().contains(needle));
            if matched {
                EvalTri::True
            } else {
                EvalTri::False
            }
        }
        Predicate::TextField { field, value } => {
            if field == "isrc" {
                let Some(raw_isrc) = row.isrc.as_deref() else {
                    return EvalTri::Unknown;
                };
                let norm_row = normalize_isrc(raw_isrc);
                if norm_row.is_empty() {
                    return EvalTri::Unknown;
                }
                let norm_val = normalize_isrc(value);
                return if !norm_val.is_empty() && norm_row.contains(&norm_val) {
                    EvalTri::True
                } else {
                    EvalTri::False
                };
            }
            let matched = match field.as_str() {
                "artist" => row.artist.to_ascii_lowercase().contains(value),
                "title" => row.title.to_ascii_lowercase().contains(value),
                "album" => row.album.to_ascii_lowercase().contains(value),
                "tag" => row
                    .tags
                    .iter()
                    .any(|t| t.to_ascii_lowercase().contains(value)),
                _ => false,
            };
            if matched {
                EvalTri::True
            } else {
                EvalTri::False
            }
        }
        Predicate::InSource(src) => in_source(row, src),
        Predicate::Kind(kind) => {
            if row.kind.as_str() == kind {
                EvalTri::True
            } else {
                EvalTri::False
            }
        }
        Predicate::NumericCompare { field, op, value } => {
            let num = extract_numeric(row, field, audio);
            num.map_or(EvalTri::Unknown, |lhs| eval_cmp(lhs, *op, *value))
        }
        Predicate::NumericRange { field, low, high } => {
            let num = extract_numeric(row, field, audio);
            num.map_or(EvalTri::Unknown, |lhs| {
                if lhs >= *low && lhs <= *high {
                    EvalTri::True
                } else {
                    EvalTri::False
                }
            })
        }
        Predicate::DateCompare { op, iso, .. } => {
            let Some(added) = row.added_at.as_deref() else {
                return EvalTri::Unknown;
            };
            let ord = added.cmp(iso.as_str());
            let ok = match op {
                CompareOp::Eq => added.starts_with(iso.as_str()),
                CompareOp::Ne => !added.starts_with(iso.as_str()),
                CompareOp::Lt => ord.is_lt(),
                CompareOp::Le => ord.is_le() || added.starts_with(iso.as_str()),
                CompareOp::Gt => ord.is_gt() && !added.starts_with(iso.as_str()),
                CompareOp::Ge => ord.is_ge(),
            };
            if ok { EvalTri::True } else { EvalTri::False }
        }
        Predicate::BoolFlag { field, expected } => match field.as_str() {
            "playable" => row.playable.map_or(EvalTri::Unknown, |p| {
                if p == *expected {
                    EvalTri::True
                } else {
                    EvalTri::False
                }
            }),
            "liked" => {
                if row.liked == *expected {
                    EvalTri::True
                } else {
                    EvalTri::False
                }
            }
            "local" => {
                let is_local = row.kind == crate::model::ItemKind::Local;
                if is_local == *expected {
                    EvalTri::True
                } else {
                    EvalTri::False
                }
            }
            "unique" => {
                let is_unique = !row.liked && row.playlist_count <= 1;
                if is_unique == *expected {
                    EvalTri::True
                } else {
                    EvalTri::False
                }
            }
            _ => EvalTri::Unknown,
        },
    }
}

fn normalize_isrc(raw: &str) -> String {
    raw.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn extract_numeric(row: &OccurrenceRow, field: &str, audio: Option<&AudioFeatures>) -> Option<f64> {
    match field {
        "year" => row.year.map(f64::from),
        "bpm" | "tempo" => row.bpm,
        "energy" => row.energy,
        "valence" => row.valence,
        "danceability" => audio?.danceability,
        "instrumentalness" => audio?.instrumentalness,
        "acousticness" => audio?.acousticness,
        "plays" => Some(f64::from(row.plays)),
        "skip_rate" => row.skip_rate,
        "n_pl" => Some(row.playlist_count as f64),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ItemKind;

    fn sample_row() -> OccurrenceRow {
        OccurrenceRow {
            occ: "v1/0".to_owned(),
            pos: 0,
            kind: ItemKind::Track,
            r#ref: Some("t:4uLU6".to_owned()),
            uri: Some("spotify:track:4uLU6hMCjMI75M1A2tKUQC".to_owned()),
            artist: "Massive Attack".to_owned(),
            title: "Teardrop".to_owned(),
            album: "Mezzanine".to_owned(),
            year: Some(1998),
            isrc: Some("GBAAA9800001".to_owned()),
            added_at: Some("2019-03-14T10:00:00Z".to_owned()),
            bpm: Some(77.0),
            energy: Some(0.42),
            valence: Some(0.28),
            tags: vec!["trip-hop".to_owned(), "bristol".to_owned()],
            plays: 14,
            skip_rate: Some(0.12),
            playable: None,
            playlist_count: 1,
            liked: false,
        }
    }

    #[test]
    fn parses_compound_boolean_and_ranges() {
        let expr = parse_query(
            r#"artist:"Massive Attack" (tag:trip-hop | tag:house) bpm:70..90 -liked:true"#,
        )
        .expect("valid query");
        let row = sample_row();
        assert_eq!(expr.evaluate(&row, &|_, _| EvalTri::False), EvalTri::True);
    }

    #[test]
    fn three_valued_logic_never_conflates_unknown_with_false() {
        let expr = parse_query("playable:false").expect("valid query");
        let row = sample_row();
        assert_eq!(
            expr.evaluate(&row, &|_, _| EvalTri::False),
            EvalTri::Unknown
        );
    }

    #[test]
    fn isrc_predicate_exact_hyphen_insensitive_missing_and_negated() {
        let row = sample_row();

        let exact = parse_query("isrc:GBAAA9800001").expect("exact isrc");
        assert_eq!(exact.evaluate(&row, &|_, _| EvalTri::False), EvalTri::True);

        let hyphenated = parse_query("isrc:gb-aaa-98-00001").expect("hyphenated isrc");
        assert_eq!(
            hyphenated.evaluate(&row, &|_, _| EvalTri::False),
            EvalTri::True
        );

        let prefix = parse_query("isrc:GB-AAA").expect("prefix isrc");
        assert_eq!(prefix.evaluate(&row, &|_, _| EvalTri::False), EvalTri::True);

        let other = parse_query("isrc:USRC19900001").expect("other isrc");
        assert_eq!(other.evaluate(&row, &|_, _| EvalTri::False), EvalTri::False);

        let neg_match = parse_query("-isrc:GB-AAA-98-00001").expect("negated matching isrc");
        assert_eq!(
            neg_match.evaluate(&row, &|_, _| EvalTri::False),
            EvalTri::False
        );

        let neg_other = parse_query("-isrc:USRC19900001").expect("negated non-matching isrc");
        assert_eq!(
            neg_other.evaluate(&row, &|_, _| EvalTri::False),
            EvalTri::True
        );

        let empty_val = parse_query("isrc:---").expect("punctuation-only isrc");
        assert_eq!(
            empty_val.evaluate(&row, &|_, _| EvalTri::False),
            EvalTri::False
        );

        let mut missing_row = sample_row();
        missing_row.isrc = None;
        assert_eq!(
            exact.evaluate(&missing_row, &|_, _| EvalTri::False),
            EvalTri::Unknown
        );
        assert_eq!(
            neg_match.evaluate(&missing_row, &|_, _| EvalTri::False),
            EvalTri::Unknown
        );

        let mut blank_isrc_row = sample_row();
        blank_isrc_row.isrc = Some("---".to_owned());
        assert_eq!(
            exact.evaluate(&blank_isrc_row, &|_, _| EvalTri::False),
            EvalTri::Unknown
        );
    }

    #[test]
    fn query_parse_errors_include_fix_and_examples() {
        let cases = [
            r#"artist:"Massive Attack"#,
            "(tag:trip-hop | tag:house",
            "tag:trip-hop |",
            "()",
            "not",
            "liked:maybe",
            "playable=maybe",
            "bpm:fast..130",
            "bpm:120..fast",
            "bpm>=fast",
            "tag:house)",
        ];

        for raw in cases {
            let err = parse_query(raw).expect_err(&format!("expected error for `{raw}`"));
            let env = err.to_envelope();
            assert_eq!(env.code, "E_BAD_ARG", "wrong code for `{raw}`");
            assert!(
                env.fix.as_deref().is_some_and(|s| !s.is_empty()),
                "missing fix for `{raw}`"
            );
            assert!(!env.examples.is_empty(), "missing examples for `{raw}`");
        }
    }
}
