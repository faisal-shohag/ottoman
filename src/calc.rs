//! Exact arithmetic for the `calculate` tool. The voice model gets sums wrong in its head ("5 + 5 = 9").

/// Evaluates `+ - * / % ^`, parentheses and `sqrt()` exactly as written, without eval.
pub fn calculate(expression: &str) -> Result<f64, String> {
    let src: String = expression.replace('×', "*").replace(['x', 'X'], "*").replace('÷', "/").replace("**", "^").replace(',', "");
    let mut p = Parser { s: src.as_bytes(), i: 0, expression };
    let v = p.expr()?;
    p.skip();
    if p.i < p.s.len() {
        return Err(format!("Unexpected \"{}\" in \"{expression}\".", src[p.i..].trim()));
    }
    if !v.is_finite() {
        return Err(format!("\"{expression}\" has no finite result (division by zero?)."));
    }
    // Round away float noise like 0.30000000000000004.
    Ok(format!("{v:.12e}").parse::<f64>().unwrap_or(v))
}

/// Formats a result the way JavaScript would: no trailing ".0".
pub fn format(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 { format!("{}", v as i64) } else { format!("{v}") }
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    expression: &'a str,
}

impl Parser<'_> {
    fn skip(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn take(&mut self, c: u8) -> bool {
        self.skip();
        if self.s.get(self.i) == Some(&c) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    fn expr(&mut self) -> Result<f64, String> {
        let mut v = self.term()?;
        loop {
            if self.take(b'+') {
                v += self.term()?;
            } else if self.take(b'-') {
                v -= self.term()?;
            } else {
                return Ok(v);
            }
        }
    }
    fn term(&mut self) -> Result<f64, String> {
        let mut v = self.power()?;
        loop {
            if self.take(b'*') {
                v *= self.power()?;
            } else if self.take(b'/') {
                v /= self.power()?;
            } else if self.take(b'%') {
                v %= self.power()?;
            } else {
                return Ok(v);
            }
        }
    }
    fn power(&mut self) -> Result<f64, String> {
        let base = self.unary()?;
        if self.take(b'^') { Ok(base.powf(self.power()?)) } else { Ok(base) }
    }
    fn unary(&mut self) -> Result<f64, String> {
        if self.take(b'-') {
            Ok(-self.unary()?)
        } else if self.take(b'+') {
            self.unary()
        } else {
            self.primary()
        }
    }
    fn close(&mut self) -> Result<(), String> {
        if self.take(b')') { Ok(()) } else { Err(format!("Missing \")\" in \"{}\".", self.expression)) }
    }
    fn primary(&mut self) -> Result<f64, String> {
        if self.take(b'(') {
            let v = self.expr()?;
            self.close()?;
            return Ok(v);
        }
        self.skip();
        let rest = &self.s[self.i..];
        if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(b"sqrt") {
            self.i += 4;
            if !self.take(b'(') {
                return Err(format!("Missing \"(\" after sqrt in \"{}\".", self.expression));
            }
            let v = self.expr()?;
            self.close()?;
            return Ok(v.sqrt());
        }
        let start = self.i;
        while self.i < self.s.len() && (self.s[self.i].is_ascii_digit() || self.s[self.i] == b'.') {
            self.i += 1;
        }
        // Exponent like 1e5 or 2.5e-3.
        if self.i > start && matches!(self.s.get(self.i), Some(b'e' | b'E')) {
            let save = self.i;
            self.i += 1;
            if matches!(self.s.get(self.i), Some(b'+' | b'-')) {
                self.i += 1;
            }
            let digits = self.i;
            while self.i < self.s.len() && self.s[self.i].is_ascii_digit() {
                self.i += 1;
            }
            if self.i == digits {
                self.i = save;
            }
        }
        let text = std::str::from_utf8(&self.s[start..self.i]).unwrap_or_default();
        text.parse::<f64>().map_err(|_| {
            let rest = String::from_utf8_lossy(&self.s[start..]).trim().to_string();
            format!("Cannot read \"{}\" as a number.", if rest.is_empty() { self.expression.to_string() } else { rest })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates() {
        for (e, want) in [
            ("5 + 5", 10.0),
            ("12 * 3 + 4", 40.0),
            ("(12*3+4)/8", 5.0),
            ("100 ÷ 8", 12.5),
            ("7 × 6", 42.0),
            ("2 ^ 10", 1024.0),
            ("2 ** 3 ** 2", 512.0),
            ("-3 + 1", -2.0),
            ("sqrt(144)", 12.0),
            ("0.1 + 0.2", 0.3),
            ("1,250 * 2", 2500.0),
            ("10 % 4", 2.0),
        ] {
            assert_eq!(calculate(e).unwrap(), want, "{e}");
        }
        assert_eq!(format(calculate("5 + 5").unwrap()), "10");
    }

    #[test]
    fn rejects() {
        for e in ["5 / 0", "2 +", "alert(1)", "(1 + 2", "3 3"] {
            assert!(calculate(e).is_err(), "{e}");
        }
    }
}
