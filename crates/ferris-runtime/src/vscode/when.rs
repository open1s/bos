//! VS Code `when` clauses, evaluated against a context key set.
//!
//! Menus, view visibility and keybindings all gate on the same expression
//! language (`element == 'commit' && canShipNow && !altKeyPressed`). A host
//! that ignored the clause would either drop every contribution or show the
//! items the extension disabled, so a webview context menu needs it to decide
//! what the page paints.

use serde_json::Value;

/// Whether one `when` clause holds for a context key set.
///
/// A key the context does not define is `false`: in the workbench an unset
/// context key never satisfies a clause. A clause that does not parse is
/// `false` too, matching the workbench, which drops a malformed contribution
/// instead of showing it unconditionally.
pub fn matches(clause: &str, context: &Value) -> bool {
    if clause.trim().is_empty() {
        return true;
    }
    Parser::new(clause)
        .parse()
        .is_some_and(|expression| expression.holds(context))
}

#[derive(Debug)]
enum Expression {
    And(Box<Expression>, Box<Expression>),
    Or(Box<Expression>, Box<Expression>),
    Not(Box<Expression>),
    Key(String),
    Compare {
        key: String,
        operator: Operator,
        operand: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Operator {
    Equals,
    NotEquals,
    Match,
    NotMatch,
    Greater,
    GreaterOrEqual,
    Less,
    LessOrEqual,
    In,
    NotIn,
}

impl Expression {
    fn holds(&self, context: &Value) -> bool {
        match self {
            Expression::And(left, right) => left.holds(context) && right.holds(context),
            Expression::Or(left, right) => left.holds(context) || right.holds(context),
            Expression::Not(inner) => !inner.holds(context),
            Expression::Key(key) => truthy(lookup(context, key)),
            Expression::Compare {
                key,
                operator,
                operand,
            } => compare(lookup(context, key), *operator, operand),
        }
    }
}

/// A context value's truth, with the workbench's JavaScript truthiness: an
/// empty string and a zero are false, and so is a key that is not set.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

/// Look one context key up, matching the workbench where keys compare without
/// regard to case.
///
/// A dotted key also descends into an object-valued key, which is how
/// `setContext('agentMenu', { giveCheckout: true })` feeds a
/// `agentMenu.giveCheckout` clause.
fn lookup<'a>(context: &'a Value, key: &str) -> Option<&'a Value> {
    let map = context.as_object()?;
    let found = map.get(key).or_else(|| {
        map.iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value)
    });
    if found.is_some() {
        return found;
    }
    let (head, tail) = key.split_once('.')?;
    let nested = map.get(head).or_else(|| {
        map.iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(head))
            .map(|(_, value)| value)
    })?;
    lookup(nested, tail)
}

/// A context value as the text a clause compares it against.
///
/// An unset key reads as `false`, which is what makes the workbench's
/// `key == false` sugar — `not(key)` — work for a key nobody set.
fn text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "false".to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(other) => other.to_string(),
    }
}

fn compare(value: Option<&Value>, operator: Operator, operand: &str) -> bool {
    match operator {
        Operator::Equals => text(value) == operand,
        Operator::NotEquals => text(value) != operand,
        Operator::Match | Operator::NotMatch => {
            let Some(value) = value.and_then(Value::as_str) else {
                return false;
            };
            let matched = regex(operand).is_some_and(|pattern| pattern.is_match(value));
            if operator == Operator::Match {
                matched
            } else {
                !matched
            }
        }
        Operator::Greater
        | Operator::GreaterOrEqual
        | Operator::Less
        | Operator::LessOrEqual => {
            let (Some(left), Ok(right)) = (
                value.and_then(Value::as_f64),
                operand.parse::<f64>(),
            ) else {
                return false;
            };
            match operator {
                Operator::Greater => left > right,
                Operator::GreaterOrEqual => left >= right,
                Operator::Less => left < right,
                _ => left <= right,
            }
        }
        Operator::In | Operator::NotIn => {
            let listed = operand
                .trim_start_matches('[')
                .trim_end_matches(']')
                .split(',')
                .map(|item| item.trim().trim_matches(['\'', '"']))
                .any(|item| item == text(value));
            if operator == Operator::In {
                listed
            } else {
                !listed
            }
        }
    }
}

/// Compile one `/pattern/flags` operand, the only regex form a clause carries.
fn regex(operand: &str) -> Option<regex::Regex> {
    let (body, flags) = operand.strip_prefix('/')?.rsplit_once('/')?;
    let mut builder = regex::RegexBuilder::new(body);
    for flag in flags.chars() {
        match flag {
            'i' => {
                builder.case_insensitive(true);
            }
            'm' => {
                builder.multi_line(true);
            }
            's' => {
                builder.dot_matches_new_line(true);
            }
            _ => return None,
        }
    }
    builder.build().ok()
}

struct Parser<'a> {
    input: &'a str,
    at: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self { input, at: 0 }
    }

    fn parse(mut self) -> Option<Expression> {
        let expression = self.disjunction()?;
        self.skip_space();
        (self.at == self.input.len()).then_some(expression)
    }

    fn rest(&self) -> &'a str {
        &self.input[self.at..]
    }

    fn skip_space(&mut self) {
        self.at += self
            .rest()
            .len()
            .saturating_sub(self.rest().trim_start().len());
    }

    fn consume(&mut self, text: &str) -> bool {
        self.skip_space();
        if self.rest().starts_with(text) {
            self.at += text.len();
            return true;
        }
        false
    }

    fn disjunction(&mut self) -> Option<Expression> {
        let mut left = self.conjunction()?;
        while self.consume("||") {
            left = Expression::Or(Box::new(left), Box::new(self.conjunction()?));
        }
        Some(left)
    }

    fn conjunction(&mut self) -> Option<Expression> {
        let mut left = self.negation()?;
        while self.consume("&&") {
            left = Expression::And(Box::new(left), Box::new(self.negation()?));
        }
        Some(left)
    }

    fn negation(&mut self) -> Option<Expression> {
        if self.consume("!") {
            return Some(Expression::Not(Box::new(self.negation()?)));
        }
        self.atom()
    }

    fn atom(&mut self) -> Option<Expression> {
        if self.consume("(") {
            let inner = self.disjunction()?;
            if !self.consume(")") {
                return None;
            }
            return Some(inner);
        }
        let key = self.word()?;
        let Some(operator) = self.operator() else {
            return Some(Expression::Key(key));
        };
        let operand = self.operand()?;
        Some(Expression::Compare {
            key,
            operator,
            operand,
        })
    }

    /// A context key: dotted identifiers, as in `resourceLangId` or
    /// `agentMenu.giveCheckout`.
    fn word(&mut self) -> Option<String> {
        self.skip_space();
        let end = self
            .rest()
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
            .unwrap_or(self.rest().len());
        if end == 0 {
            return None;
        }
        let word = self.rest()[..end].to_string();
        self.at += end;
        // A key that is only an operator word is not a key.
        if matches!(word.as_str(), "in" | "not") {
            return None;
        }
        Some(word)
    }

    fn operator(&mut self) -> Option<Operator> {
        self.skip_space();
        let rest = self.rest();
        let symbol = [
            ("!=~", Operator::NotMatch),
            ("==", Operator::Equals),
            ("!=", Operator::NotEquals),
            ("<>", Operator::NotEquals),
            ("=~", Operator::Match),
            (">=", Operator::GreaterOrEqual),
            ("<=", Operator::LessOrEqual),
            (">", Operator::Greater),
            ("<", Operator::Less),
        ]
        .into_iter()
        .find(|(text, _)| rest.starts_with(text));
        if let Some((text, operator)) = symbol {
            self.at += text.len();
            return Some(operator);
        }
        for (text, operator) in [("not in", Operator::NotIn), ("in", Operator::In)] {
            let Some(after) = rest.strip_prefix(text) else {
                continue;
            };
            if after.starts_with(char::is_whitespace) {
                self.at += text.len();
                return Some(operator);
            }
        }
        None
    }

    /// The value side of a comparison: a quoted string, a `/regex/flags`, or a
    /// bare word such as `commit`, `true` or `3`.
    fn operand(&mut self) -> Option<String> {
        self.skip_space();
        let rest = self.rest();
        let quote = rest.chars().next()?;
        if quote == '\'' || quote == '"' {
            let body = &rest[quote.len_utf8()..];
            let end = body.find(quote)?;
            self.at += quote.len_utf8() + end + quote.len_utf8();
            return Some(body[..end].to_string());
        }
        if quote == '[' {
            // An `in` list: `[commit, file]`, spaces included.
            let end = rest.find(']')?;
            self.at += end + 1;
            return Some(rest[..=end].to_string());
        }
        if quote == '/' {
            // A regex operand keeps its slashes and flags: only `regex` knows
            // what to do with them.
            let body = &rest[1..];
            let end = body.rfind('/')?;
            self.at += 1 + end + 1;
            let flags: String = body[end + 1..]
                .chars()
                .take_while(|c| c.is_ascii_alphabetic())
                .collect();
            self.at += flags.len();
            return Some(format!("/{}/{}", &body[..end], flags));
        }
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '(' | '&' | '|'))
            .unwrap_or(rest.len());
        if end == 0 {
            return None;
        }
        let operand = rest[..end].to_string();
        self.at += end;
        Some(operand)
    }
}

#[cfg(test)]
mod tests {
    use super::matches;
    use serde_json::json;

    /// The clause VisualJJ puts on every commit menu item: the element under
    /// the pointer, the page it is in, and the flags its context data set.
    #[test]
    fn a_menu_clause_reads_the_page_context() {
        let context = json!({
            "element": "commit",
            "webviewId": "visualjj.isl",
            "canNewChange": true,
            "altKeyPressed": false,
        });
        assert!(matches(
            "webviewId == 'visualjj.isl' && element == 'commit' && canNewChange && !altKeyPressed",
            &context
        ));
        // Held alt takes the other branch of the same command.
        assert!(!matches(
            "webviewId == 'visualjj.isl' && element == 'commit' && canNewChange && !altKeyPressed",
            &json!({ "element": "commit", "webviewId": "visualjj.isl", "canNewChange": true, "altKeyPressed": true })
        ));
        // Another element's flag does not leak into this one.
        assert!(!matches(
            "webviewId == 'visualjj.isl' && element == 'commit' && canCreateRequest && !altKeyPressed",
            &context
        ));
    }

    #[test]
    fn unset_keys_are_false_and_negation_makes_them_true() {
        let context = json!({ "element": "file" });
        assert!(!matches("canSplitUp", &context));
        assert!(matches("!canSplitUp", &context));
        assert!(matches("element == 'file'", &context));
        assert!(!matches("element == 'commit'", &context));
        assert!(matches("element != 'commit'", &context));
        assert!(matches("element == \"file\" || canSplitUp", &context));
        assert!(matches("(element == 'file' || canSplitUp) && !canTrack", &context));
    }

    #[test]
    fn unquoted_values_and_booleans_compare_like_the_workbench() {
        let context = json!({ "element": "request", "canShip": true, "stack": 3 });
        assert!(matches("element == request", &context));
        assert!(matches("canShip == true", &context));
        assert!(!matches("canShip == false", &context));
        assert!(matches("canShip", &context));
        // An unset key compares equal to `false`, which is the sugar the
        // workbench desugars into `!key`.
        assert!(matches("absent == false", &context));
        assert!(!matches("absent == true", &context));
        assert!(matches("stack > 2", &context));
        assert!(matches("stack >= 3 && stack < 4", &context));
        assert!(!matches("stack > 3", &context));
    }

    #[test]
    fn regex_and_membership_clauses_match() {
        let context = json!({ "resourceFilename": "VisualJJ.tsx", "kind": "commit" });
        assert!(matches("resourceFilename =~ /visualjj/i", &context));
        assert!(!matches("resourceFilename =~ /^visualjj/", &context));
        assert!(matches("resourceFilename !=~ /^visualjj/", &context));
        assert!(matches("kind in [commit, file]", &context));
        assert!(!matches("kind in [request]", &context));
        assert!(matches("kind not in request", &context));
    }

    #[test]
    fn a_clause_that_does_not_parse_is_false() {
        let context = json!({ "element": "commit" });
        assert!(!matches("element ==", &context));
        assert!(!matches("(element == 'commit'", &context));
        assert!(!matches("element == 'commit' &&", &context));
        assert!(!matches("= 'commit'", &context));
        assert!(matches("", &json!({})), "an empty clause gates nothing");
    }
}
