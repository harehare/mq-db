//! Bounds how deep a statement's AST can get. The parser builds `a OR b OR …`
//! iteratively, but planning, evaluating and dropping it recurse, and a stack
//! overflow aborts the process.

use sqlparser::dialect::GenericDialect;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, Tokenizer};

use crate::MqdbError;

/// Tokens in one comma-separated item. Every level of nesting takes at least
/// one, so this also bounds the depth.
const MAX_DEPTH: usize = 2048;

/// One bracket level.
#[derive(Default)]
struct Frame {
    /// Tokens in the current item.
    tokens: usize,
    /// Deepest bracket inside the current item.
    child: usize,
    /// Deepest finished item.
    item: usize,
    /// `UNION` and friends, whose chain runs across commas.
    set_ops: usize,
}

impl Frame {
    fn end_item(&mut self) {
        self.item = self.item.max(self.tokens + self.child);
        (self.tokens, self.child) = (0, 0);
    }

    fn depth(&mut self) -> usize {
        self.end_item();
        self.item + self.set_ops
    }
}

pub(super) fn check(sql: &str) -> Result<(), MqdbError> {
    // A tokenizer error is left for the parser to report.
    let Ok(tokens) = Tokenizer::new(&GenericDialect {}, sql).tokenize() else {
        return Ok(());
    };
    let mut stack = vec![Frame::default()];
    let mut deepest = 0;

    for token in tokens {
        let nested = stack.len() > 1;
        let Some(top) = stack.last_mut() else { break };

        match token {
            Token::Whitespace(_) => {}
            Token::Comma => top.end_item(),
            Token::SemiColon => {
                deepest = deepest.max(top.depth());
                *top = Frame::default();
            }
            Token::LParen | Token::LBracket | Token::LBrace => {
                top.tokens += 1;
                stack.push(Frame::default());
            }
            Token::RParen | Token::RBracket | Token::RBrace if nested => {
                let depth = stack.pop().map_or(0, |mut f| f.depth());

                if let Some(parent) = stack.last_mut() {
                    parent.child = parent.child.max(depth);
                }
            }
            Token::Word(w)
                if matches!(
                    w.keyword,
                    Keyword::UNION | Keyword::INTERSECT | Keyword::EXCEPT
                ) =>
            {
                top.set_ops += 1;
            }
            _ => top.tokens += 1,
        }
    }

    // Brackets left open still count.
    let open: usize = stack.iter_mut().map(Frame::depth).sum();

    if deepest.max(open) > MAX_DEPTH {
        return Err(MqdbError::SqlParse(format!(
            "expression too deeply nested (limit {MAX_DEPTH} tokens per item); \
             use IN (…) instead of a long chain of OR"
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case::or("SELECT 1 WHERE ", "1=1 OR ", "1=1")]
    #[case::plus("SELECT ", "1+", "1")]
    #[case::union("", "SELECT 1, 2 UNION ", "SELECT 1, 2")]
    #[case::subscript("SELECT a", "[1]", "")]
    #[case::inside_brackets("SELECT (", "1+", "1)")]
    #[case::unclosed("SELECT (", "1+", "1")]
    fn long_chains_are_rejected(#[case] head: &str, #[case] link: &str, #[case] tail: &str) {
        assert!(check(&format!("{head}{}{tail}", link.repeat(3000))).is_err());
    }

    #[rstest]
    #[case::in_list("SELECT 1 WHERE 1 IN (", "1,", "1)")]
    #[case::rows("INSERT INTO t VALUES ", "(-1, 'a'),", "(2, 'b')")]
    #[case::columns("SELECT ", "a + 1, ", "b")]
    #[case::statements("", "SELECT 1; ", "")]
    fn long_lists_are_accepted(#[case] head: &str, #[case] item: &str, #[case] tail: &str) {
        check(&format!("{head}{}{tail}", item.repeat(3000))).unwrap();
    }

    /// The longest accepted chain must fit the server's thread stack.
    #[test]
    fn the_deepest_accepted_chain_runs() {
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(|| {
                let sql = format!("SELECT 1 WHERE {}1=1", "1=1 OR ".repeat(500));
                let store = crate::DocumentStore::new();
                crate::SqlEngine::new(&store)
                    .unwrap()
                    .execute(&sql)
                    .unwrap();
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
