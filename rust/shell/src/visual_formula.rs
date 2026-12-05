use std::collections::{HashMap, HashSet};

// ---------------------------------------------------------------------------
// Formula compiler
// ---------------------------------------------------------------------------

/// Arithmetic over numbers, input ids, + - * / % ^, parentheses, and the
/// fixed function set. Compiled once; evaluation never parses agent text.
#[derive(Clone, Debug, PartialEq)]
pub struct InlineVisualFormula {
    root: FormulaNode,
}

impl InlineVisualFormula {
    /// NaN when the result is not a finite number (division by zero, sqrt of
    /// a negative).
    pub fn evaluate(&self, values: &HashMap<String, f64>) -> f64 {
        let result = evaluate_node(&self.root, values);
        if result.is_finite() { result } else { f64::NAN }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum FormulaNode {
    Number(f64),
    Variable(String),
    Negate(Box<FormulaNode>),
    Binary {
        operator: BinaryOperator,
        left: Box<FormulaNode>,
        right: Box<FormulaNode>,
    },
    Call {
        function: FormulaFunction,
        args: Vec<FormulaNode>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinaryOperator {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    Power,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FormulaFunction {
    Min,
    Max,
    Round,
    Floor,
    Ceil,
    Abs,
    Sqrt,
}

impl FormulaFunction {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "min" => Some(Self::Min),
            "max" => Some(Self::Max),
            "round" => Some(Self::Round),
            "floor" => Some(Self::Floor),
            "ceil" => Some(Self::Ceil),
            "abs" => Some(Self::Abs),
            "sqrt" => Some(Self::Sqrt),
            _ => None,
        }
    }

    fn arity(self) -> (usize, usize) {
        match self {
            Self::Min | Self::Max => (1, 16),
            Self::Round => (1, 2),
            Self::Floor | Self::Ceil | Self::Abs | Self::Sqrt => (1, 1),
        }
    }
}

/// Compiles a formula against the visible input/output names. Unknown names
/// and syntax errors are reported, never evaluated.
pub fn compile_inline_visual_formula(
    source: &str,
    variables: &HashSet<String>,
) -> Result<InlineVisualFormula, String> {
    let tokens = tokenize(source)?;
    let mut parser = FormulaParser {
        tokens: &tokens,
        position: 0,
        variables,
    };
    let root = parser.parse_additive()?;
    if let Some(token) = tokens.get(parser.position) {
        return Err(format!("unexpected \"{token}\""));
    }
    Ok(InlineVisualFormula { root })
}

fn tokenize(source: &str) -> Result<Vec<String>, String> {
    let characters: Vec<char> = source.chars().collect();
    let mut tokens = Vec::new();
    let mut position = 0;
    while position < characters.len() {
        while position < characters.len() && characters[position].is_whitespace() {
            position += 1;
        }
        if position >= characters.len() {
            break;
        }
        let start = position;
        let first = characters[position];
        if first.is_ascii_digit() || (first == '.' && next_is_digit(&characters, position)) {
            if first == '.' {
                position += 1;
            } else {
                while position < characters.len() && characters[position].is_ascii_digit() {
                    position += 1;
                }
                if position < characters.len()
                    && characters[position] == '.'
                    && next_is_digit(&characters, position)
                {
                    position += 1;
                }
            }
            while position < characters.len() && characters[position].is_ascii_digit() {
                position += 1;
            }
            tokens.push(characters[start..position].iter().collect());
            continue;
        }
        if first.is_ascii_alphabetic() || first == '_' {
            while position < characters.len()
                && (characters[position].is_ascii_alphanumeric() || characters[position] == '_')
            {
                position += 1;
            }
            tokens.push(characters[start..position].iter().collect());
            continue;
        }
        if !"+-*/%^(),".contains(first) {
            return Err(format!("unexpected \"{first}\""));
        }
        position += 1;
        tokens.push(first.to_string());
    }
    Ok(tokens)
}

fn next_is_digit(characters: &[char], position: usize) -> bool {
    characters
        .get(position + 1)
        .is_some_and(|character| character.is_ascii_digit())
}

struct FormulaParser<'a> {
    tokens: &'a [String],
    position: usize,
    variables: &'a HashSet<String>,
}

impl FormulaParser<'_> {
    fn peek(&self) -> Option<&str> {
        self.tokens.get(self.position).map(String::as_str)
    }

    fn advance(&mut self) -> Option<String> {
        let token = self.tokens.get(self.position).cloned();
        self.position += 1;
        token
    }

    fn expect(&mut self, expected: &str) -> Result<(), String> {
        if self.peek() != Some(expected) {
            return Err(format!("expected \"{expected}\""));
        }
        self.position += 1;
        Ok(())
    }

    fn parse_additive(&mut self) -> Result<FormulaNode, String> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let operator = match self.peek() {
                Some("+") => BinaryOperator::Add,
                Some("-") => BinaryOperator::Subtract,
                _ => break,
            };
            self.position += 1;
            let right = self.parse_multiplicative()?;
            left = FormulaNode::Binary {
                operator,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<FormulaNode, String> {
        let mut left = self.parse_unary()?;
        loop {
            let operator = match self.peek() {
                Some("*") => BinaryOperator::Multiply,
                Some("/") => BinaryOperator::Divide,
                Some("%") => BinaryOperator::Remainder,
                _ => break,
            };
            self.position += 1;
            let right = self.parse_unary()?;
            left = FormulaNode::Binary {
                operator,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<FormulaNode, String> {
        if self.peek() == Some("-") {
            self.position += 1;
            return Ok(FormulaNode::Negate(Box::new(self.parse_unary()?)));
        }
        if self.peek() == Some("+") {
            self.position += 1;
            return self.parse_unary();
        }
        self.parse_power()
    }

    fn parse_power(&mut self) -> Result<FormulaNode, String> {
        let base = self.parse_primary()?;
        if self.peek() != Some("^") {
            return Ok(base);
        }
        self.position += 1;
        let exponent = self.parse_unary()?;
        Ok(FormulaNode::Binary {
            operator: BinaryOperator::Power,
            left: Box::new(base),
            right: Box::new(exponent),
        })
    }

    fn parse_primary(&mut self) -> Result<FormulaNode, String> {
        let Some(token) = self.advance() else {
            return Err("formula ends early".to_string());
        };
        if token == "(" {
            let inner = self.parse_additive()?;
            self.expect(")")?;
            return Ok(inner);
        }
        let first = token.chars().next().unwrap_or_default();
        if first.is_ascii_digit() || first == '.' {
            return token
                .parse::<f64>()
                .map(FormulaNode::Number)
                .map_err(|_| format!("unexpected \"{token}\""));
        }
        if first.is_ascii_alphabetic() || first == '_' {
            if self.peek() == Some("(") {
                let Some(function) = FormulaFunction::from_name(&token) else {
                    return Err(format!("unknown function \"{token}\""));
                };
                self.position += 1;
                let mut args = Vec::new();
                if self.peek() != Some(")") {
                    args.push(self.parse_additive()?);
                    while self.peek() == Some(",") {
                        self.position += 1;
                        args.push(self.parse_additive()?);
                    }
                }
                self.expect(")")?;
                let (minimum, maximum) = function.arity();
                if args.len() < minimum || args.len() > maximum {
                    let count = if minimum == maximum {
                        minimum.to_string()
                    } else {
                        format!("{minimum} to {maximum}")
                    };
                    let plural = if count == "1" { "" } else { "s" };
                    return Err(format!("{token} takes {count} value{plural}"));
                }
                return Ok(FormulaNode::Call { function, args });
            }
            if !self.variables.contains(&token) {
                return Err(format!("unknown input \"{token}\""));
            }
            return Ok(FormulaNode::Variable(token));
        }
        Err(format!("unexpected \"{token}\""))
    }
}

fn evaluate_node(node: &FormulaNode, values: &HashMap<String, f64>) -> f64 {
    match node {
        FormulaNode::Number(value) => *value,
        FormulaNode::Variable(name) => values.get(name).copied().unwrap_or(f64::NAN),
        FormulaNode::Negate(operand) => -evaluate_node(operand, values),
        FormulaNode::Binary {
            operator,
            left,
            right,
        } => {
            let left = evaluate_node(left, values);
            let right = evaluate_node(right, values);
            match operator {
                BinaryOperator::Add => left + right,
                BinaryOperator::Subtract => left - right,
                BinaryOperator::Multiply => left * right,
                BinaryOperator::Divide => left / right,
                BinaryOperator::Remainder => left % right,
                BinaryOperator::Power => js_exponentiate(left, right),
            }
        }
        FormulaNode::Call { function, args } => {
            let args: Vec<f64> = args
                .iter()
                .map(|argument| evaluate_node(argument, values))
                .collect();
            apply_function(*function, &args)
        }
    }
}

fn apply_function(function: FormulaFunction, args: &[f64]) -> f64 {
    match function {
        FormulaFunction::Min => js_min(args),
        FormulaFunction::Max => js_max(args),
        FormulaFunction::Round => {
            let value = args.first().copied().unwrap_or(0.0);
            let digits = args.get(1).copied().unwrap_or(0.0);
            let exponent = digits.trunc();
            let factor = if exponent.is_nan() {
                f64::NAN
            } else {
                10f64.powi(exponent.clamp(0.0, 10.0) as i32)
            };
            js_round(value * factor) / factor
        }
        FormulaFunction::Floor => args.first().copied().unwrap_or(0.0).floor(),
        FormulaFunction::Ceil => args.first().copied().unwrap_or(0.0).ceil(),
        FormulaFunction::Abs => args.first().copied().unwrap_or(0.0).abs(),
        FormulaFunction::Sqrt => args.first().copied().unwrap_or(0.0).sqrt(),
    }
}

/// `Math.min` propagates NaN where `f64::min` would pick the other operand,
/// and prefers -0 over +0.
fn js_min(args: &[f64]) -> f64 {
    let mut result = f64::INFINITY;
    for value in args {
        if value.is_nan() {
            return f64::NAN;
        }
        if *value < result || (*value == 0.0 && result == 0.0 && value.is_sign_negative()) {
            result = *value;
        }
    }
    result
}

/// `Math.max` propagates NaN where `f64::max` would pick the other operand,
/// and prefers +0 over -0.
fn js_max(args: &[f64]) -> f64 {
    let mut result = f64::NEG_INFINITY;
    for value in args {
        if value.is_nan() {
            return f64::NAN;
        }
        if *value > result || (*value == 0.0 && result == 0.0 && !value.is_sign_negative()) {
            result = *value;
        }
    }
    result
}

/// Number::exponentiate. `f64::powf` differs at the edges the ECMAScript
/// algorithm spells out: a NaN exponent is NaN even for base 1, and a base of
/// ±1 raised to ±Infinity is NaN.
fn js_exponentiate(base: f64, exponent: f64) -> f64 {
    if exponent.is_nan() {
        return f64::NAN;
    }
    if exponent == 0.0 {
        return 1.0;
    }
    if base.is_nan() {
        return f64::NAN;
    }
    if base.abs() == 1.0 && exponent.is_infinite() {
        return f64::NAN;
    }
    base.powf(exponent)
}

/// `Math.round`: nearest integer, ties toward positive infinity. Rust's
/// `f64::round` rounds ties away from zero, which differs for negatives.
fn js_round(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    let floor = value.floor();
    let rounded = if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    };
    if rounded == 0.0 && value.is_sign_negative() {
        -0.0
    } else {
        rounded
    }
}
