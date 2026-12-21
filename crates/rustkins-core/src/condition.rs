//! Small expression language for step `when` conditions.

use crate::error::{Result, RustkinsError};

/// A value in a condition: a quoted literal or a variable reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operand {
    Literal(String),
    Variable(String),
}

/// Comparison operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareOp {
    Eq,
    Ne,
}

/// Parsed condition expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    Or(Box<Condition>, Box<Condition>),
    And(Box<Condition>, Box<Condition>),
    Not(Box<Condition>),
    Compare(Operand, CompareOp, Operand),
    Truthy(Operand),
}

/// Parse and validate a condition string.
pub fn parse_condition(input: &str) -> Result<Condition> {
    let source = input.trim();
    if source.is_empty() {
        return Err(RustkinsError::Validation(
            "condition must not be empty".to_owned(),
        ));
    }
    if source.chars().count() > 512 {
        return Err(RustkinsError::Validation(
            "condition must be at most 512 characters".to_owned(),
        ));
    }
    let mut parser = Parser {
        source,
        chars: source.chars().collect(),
        pos: 0,
    };
    let condition = parser.parse_or()?;
    parser.skip_ws();
    if parser.pos < parser.chars.len() {
        return Err(parser.error("unexpected text after expression"));
    }
    Ok(condition)
}

/// Evaluate a condition. Variables that are not set resolve to an empty string.
pub fn evaluate_condition(condition: &Condition, lookup: &dyn Fn(&str) -> Option<String>) -> bool {
    match condition {
        Condition::Or(left, right) => {
            evaluate_condition(left, lookup) || evaluate_condition(right, lookup)
        }
        Condition::And(left, right) => {
            evaluate_condition(left, lookup) && evaluate_condition(right, lookup)
        }
        Condition::Not(inner) => !evaluate_condition(inner, lookup),
        Condition::Compare(left, op, right) => {
            let left = operand_value(left, lookup);
            let right = operand_value(right, lookup);
            match op {
                CompareOp::Eq => left == right,
                CompareOp::Ne => left != right,
            }
        }
        Condition::Truthy(operand) => {
            let value = operand_value(operand, lookup);
            !value.is_empty() && !value.eq_ignore_ascii_case("false") && value != "0"
        }
    }
}

fn operand_value(operand: &Operand, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    match operand {
        Operand::Literal(value) => value.clone(),
        Operand::Variable(name) => lookup(name).unwrap_or_default(),
    }
}

struct Parser<'a> {
    source: &'a str,
    chars: Vec<char>,
    pos: usize,
}

impl Parser<'_> {
    fn error(&self, message: &str) -> RustkinsError {
        RustkinsError::Validation(format!("invalid condition '{}': {message}", self.source))
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.pos += 1;
        }
    }

    fn starts_with(&self, text: &str) -> bool {
        text.chars().enumerate().all(|(offset, expected)| {
            self.chars
                .get(self.pos + offset)
                .is_some_and(|actual| *actual == expected)
        })
    }

    fn parse_or(&mut self) -> Result<Condition> {
        let mut left = self.parse_and()?;
        loop {
            self.skip_ws();
            if self.starts_with("||") {
                self.pos += 2;
                let right = self.parse_and()?;
                left = Condition::Or(Box::new(left), Box::new(right));
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Condition> {
        let mut left = self.parse_not()?;
        loop {
            self.skip_ws();
            if self.starts_with("&&") {
                self.pos += 2;
                let right = self.parse_not()?;
                left = Condition::And(Box::new(left), Box::new(right));
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Condition> {
        self.skip_ws();
        if self.peek() == Some('!') && !self.starts_with("!=") {
            self.pos += 1;
            let inner = self.parse_not()?;
            return Ok(Condition::Not(Box::new(inner)));
        }
        if self.starts_with("not ") || self.starts_with("not(") {
            self.pos += 3;
            let inner = self.parse_not()?;
            return Ok(Condition::Not(Box::new(inner)));
        }
        self.parse_atom()
    }

    fn parse_atom(&mut self) -> Result<Condition> {
        self.skip_ws();
        if self.peek() == Some('(') {
            self.pos += 1;
            let condition = self.parse_or()?;
            self.skip_ws();
            if self.peek() != Some(')') {
                return Err(self.error("missing ')'"));
            }
            self.pos += 1;
            return Ok(condition);
        }
        let left = self.parse_operand()?;
        self.skip_ws();
        let op = if self.starts_with("==") {
            self.pos += 2;
            CompareOp::Eq
        } else if self.starts_with("!=") {
            self.pos += 2;
            CompareOp::Ne
        } else {
            return Ok(Condition::Truthy(left));
        };
        let right = self.parse_operand()?;
        Ok(Condition::Compare(left, op, right))
    }

    fn parse_operand(&mut self) -> Result<Operand> {
        self.skip_ws();
        let Some(first) = self.peek() else {
            return Err(self.error("expected a value"));
        };
        if first == '\'' || first == '"' {
            return self.parse_string(first);
        }
        let start = self.pos;
        while let Some(ch) = self.peek() {
            if ch.is_whitespace() || matches!(ch, '=' | '!' | '&' | '|' | '(' | ')' | '\'' | '"') {
                break;
            }
            self.pos += 1;
        }
        if self.pos == start {
            return Err(self.error("expected a value"));
        }
        let name: String = self.chars[start..self.pos].iter().collect();
        if let Err(message) = validate_variable(&name) {
            return Err(self.error(&message));
        }
        Ok(Operand::Variable(name))
    }

    fn parse_string(&mut self, quote: char) -> Result<Operand> {
        self.pos += 1;
        let mut value = String::new();
        loop {
            let Some(ch) = self.peek() else {
                return Err(self.error("unterminated string"));
            };
            self.pos += 1;
            if ch == quote {
                break;
            }
            if ch == '\\' {
                let Some(escaped) = self.peek() else {
                    return Err(self.error("unterminated escape"));
                };
                self.pos += 1;
                value.push(escaped);
            } else if ch.is_control() {
                return Err(self.error("control character in string"));
            } else {
                value.push(ch);
            }
        }
        if value.chars().count() > 256 {
            return Err(self.error("string literal is too long"));
        }
        Ok(Operand::Literal(value))
    }
}

fn validate_variable(name: &str) -> std::result::Result<(), String> {
    if matches!(name, "branch" | "commit" | "job" | "build_number") {
        return Ok(());
    }
    if let Some(rest) = name
        .strip_prefix("param.")
        .or_else(|| name.strip_prefix("params."))
    {
        return crate::model::validate_parameter_name(rest).map_err(|error| match error {
            RustkinsError::Validation(message) => message,
            other => other.to_string(),
        });
    }
    if let Some(rest) = name.strip_prefix("env.") {
        return crate::pipeline::validate_env_name(rest).map_err(|error| match error {
            RustkinsError::Validation(message) => message,
            other => other.to_string(),
        });
    }
    Err(format!(
        "unknown variable '{name}' (use branch, commit, job, build_number, param.NAME or env.NAME)"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'a>(values: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            values
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        }
    }

    #[test]
    fn evaluates_comparisons_boolean_logic_and_precedence() {
        let condition = parse_condition("branch == 'main' && param.MODE != \"slow\"").unwrap();
        assert!(evaluate_condition(
            &condition,
            &lookup(&[("branch", "main"), ("param.MODE", "fast")])
        ));
        assert!(!evaluate_condition(
            &condition,
            &lookup(&[("branch", "main"), ("param.MODE", "slow")])
        ));
        assert!(!evaluate_condition(
            &condition,
            &lookup(&[("branch", "feature"), ("param.MODE", "fast")])
        ));

        let precedence = parse_condition("env.A == '1' || env.B == '1' && env.C == '1'").unwrap();
        assert!(evaluate_condition(
            &precedence,
            &lookup(&[("env.A", "1"), ("env.B", "1"), ("env.C", "0")])
        ));
        assert!(!evaluate_condition(
            &precedence,
            &lookup(&[("env.A", "0"), ("env.B", "1"), ("env.C", "0")])
        ));
        assert!(evaluate_condition(
            &precedence,
            &lookup(&[("env.A", "0"), ("env.B", "1"), ("env.C", "1")])
        ));

        let grouped = parse_condition("(env.A == '1' || env.B == '1') && env.C == '1'").unwrap();
        assert!(!evaluate_condition(
            &grouped,
            &lookup(&[("env.A", "1"), ("env.B", "1"), ("env.C", "0")])
        ));
    }

    #[test]
    fn evaluates_truthy_values_missing_variables_and_escapes() {
        let truthy = parse_condition("param.FLAG").unwrap();
        assert!(evaluate_condition(
            &truthy,
            &lookup(&[("param.FLAG", "yes")])
        ));
        assert!(!evaluate_condition(
            &truthy,
            &lookup(&[("param.FLAG", "0")])
        ));
        assert!(!evaluate_condition(&truthy, &lookup(&[])));

        let escaped = parse_condition("branch == 'it\\'s'").unwrap();
        assert!(evaluate_condition(&escaped, &lookup(&[("branch", "it's")])));

        let negated = parse_condition("!param.FLAG").unwrap();
        assert!(evaluate_condition(
            &negated,
            &lookup(&[("param.FLAG", "false")])
        ));
        assert!(!evaluate_condition(
            &negated,
            &lookup(&[("param.FLAG", "true")])
        ));
        let grouped = parse_condition("!(branch == 'main' && param.FLAG)").unwrap();
        assert!(evaluate_condition(
            &grouped,
            &lookup(&[("branch", "dev"), ("param.FLAG", "true")])
        ));
        let double = parse_condition("!!param.FLAG").unwrap();
        assert!(evaluate_condition(
            &double,
            &lookup(&[("param.FLAG", "true")])
        ));
    }

    #[test]
    fn rejects_invalid_conditions_and_variables() {
        for bad in [
            "",
            "branch ==",
            "branch == 'x",
            "branch == 'a' extra",
            "unknown == 'x'",
            "param.bad-name == 'x'",
            "env.RUSTKINS_JOB == 'x'",
            "(branch == 'x'",
        ] {
            assert!(parse_condition(bad).is_err(), "{bad:?} should be rejected");
        }
    }
}
