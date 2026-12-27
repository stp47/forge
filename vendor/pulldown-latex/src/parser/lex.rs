use crate::event::{DelimiterType, Dimension, DimensionUnit, Glue, GroupingKind, Line};

use super::{
    tables::{dvipsnames_color, primitive_color, token_to_delim},
    Argument, CharToken, ErrorKind, InnerResult, Token,
};

pub fn definition<'a>(input: &mut &'a str) -> InnerResult<(&'a str, &'a str, &'a str)> {
    let control_sequence = control_sequence(input)?;
    let (parameter_text, rest) = input.split_once('{').ok_or(ErrorKind::MissingExpansion)?;

    if let Some(idx) = parameter_text.find(['%', '}']) {
        return Err(if parameter_text.as_bytes()[idx] == b'%' {
            ErrorKind::CommentInParamText
        } else {
            ErrorKind::BracesInParamText
        });
    }

    *input = rest;
    let replacement_text = group_content(input, GroupingKind::Normal)?;

    Ok((control_sequence, parameter_text, replacement_text))
}

pub fn argument<'a>(input: &mut &'a str) -> InnerResult<Argument<'a>> {
    *input = skip_trivia(input);
    if let Some(rest) = input.strip_prefix('{') {
        *input = rest;
        let content = group_content(input, GroupingKind::Normal)?;
        Ok(Argument::Group(content))
    } else {
        Ok(Argument::Token(next_token(input)?))
    }
}

pub fn optional_argument<'a>(input: &mut &'a str) -> InnerResult<Option<&'a str>> {
    let Some(rest) = skip_trivia(input).strip_prefix('[') else {
        return Ok(None);
    };
    *input = rest;
    group_content(input, GroupingKind::OptionalArgument).map(Some)
}

pub fn brace_argument<'a>(input: &mut &'a str) -> InnerResult<&'a str> {
    *input = skip_trivia(input);
    if let Some(rest) = input.strip_prefix('{') {
        *input = rest;
        group_content(input, GroupingKind::Normal)
    } else {
        Err(ErrorKind::GroupArgument)
    }
}

pub fn group_content<'a>(input: &mut &'a str, grouping_kind: GroupingKind) -> InnerResult<&'a str> {
    if matches!(grouping_kind, GroupingKind::Normal) {
        return braced_content(input);
    }
    let start = grouping_kind.opening_str();
    let end = grouping_kind.closing_str();
    let word = matches!(
        grouping_kind,
        GroupingKind::LeftRight | GroupingKind::BeginEnd
    );
    let delimiter = |rest: &[u8], token: &str| {
        rest.starts_with(token.as_bytes())
            && !(word && rest.get(token.len()).is_some_and(u8::is_ascii_alphabetic))
    };
    let mut escaped = false;
    let mut index = 0;
    let mut depth = 0u32;
    let bytes = input.as_bytes();
    while index < bytes.len() {
        if !escaped {
            if matches!(grouping_kind, GroupingKind::OptionalArgument) && bytes[index] == b'{' {
                let mut rest = &input[index + 1..];
                group_content(&mut rest, GroupingKind::Normal)?;
                index = bytes.len() - rest.len();
                continue;
            }
            if delimiter(&bytes[index..], end) {
                if depth == 0 {
                    let content = &input[..index];
                    *input = &input[index + end.len()..];
                    return Ok(content);
                }
                depth -= 1;
                index += end.len();
                continue;
            }
            if delimiter(&bytes[index..], start) {
                depth += 1;
                index += start.len();
                continue;
            }
        }
        match bytes[index] {
            b'\\' => escaped = !escaped,
            b'%' if !escaped => {
                let Some(rest_pos) = bytes[index..].iter().position(|&c| c == b'\n') else {
                    return Err(ErrorKind::UnbalancedGroup(Some(grouping_kind)));
                };
                index += rest_pos;
            }
            _ => escaped = false,
        }
        index += 1;
    }
    *input = &input[bytes.len()..];
    Err(ErrorKind::UnbalancedGroup(Some(grouping_kind)))
}

fn braced_content<'a>(input: &mut &'a str) -> InnerResult<&'a str> {
    let bytes = input.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'}' if depth == 0 => {
                let group = &input[..i];
                *input = &input[i + 1..];
                return Ok(group);
            }
            b'}' => depth -= 1,
            b'{' => depth += 1,
            b'\\' => i += 1,
            b'%' => {
                let Some(end) = bytes[i..].iter().position(|&b| b == b'\n') else {
                    break;
                };
                i += end;
            }
            _ => {}
        }
        i += 1;
    }
    *input = &input[bytes.len()..];
    Err(ErrorKind::UnbalancedGroup(Some(GroupingKind::Normal)))
}

pub(super) fn ends_in_control_word(s: &str) -> bool {
    let prefix = s.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    prefix.len() != s.len()
        && prefix
            .as_bytes()
            .iter()
            .rev()
            .take_while(|&&b| b == b'\\')
            .count()
            % 2
            == 1
}

pub(super) fn delimited_argument<'a>(
    input: &mut &'a str,
    suffix: &str,
    before_brace: bool,
) -> InnerResult<&'a str> {
    let word = ends_in_control_word(suffix);
    let mut rest = *input;
    let mut first_group: Option<&str> = None;
    while let Some(ch) = rest.chars().next() {
        if let Some(tail) = rest.strip_prefix(suffix) {
            if (!before_brace || tail.starts_with('{'))
                && !(word && tail.as_bytes().first().is_some_and(u8::is_ascii_alphabetic))
            {
                let len = input.len() - rest.len();
                let argument = first_group
                    .filter(|s| s.len() + 2 == len)
                    .unwrap_or(&input[..len]);
                *input = tail;
                return Ok(argument);
            }
        }
        let first = rest.len() == input.len();
        rest = &rest[ch.len_utf8()..];
        match ch {
            '\\' => {
                rhs_control_sequence(&mut rest)?;
            }
            '%' => {
                rest = rest
                    .split_once('\n')
                    .ok_or(ErrorKind::MacroSuffixNotFound)?
                    .1
            }
            '{' => {
                let group = braced_content(&mut rest)?;
                if first {
                    first_group = Some(group);
                }
            }
            _ => {}
        }
    }
    *input = rest;
    Err(ErrorKind::MacroSuffixNotFound)
}

pub fn side_scripts<'a>(input: &mut &'a str) -> InnerResult<[&'a str; 2]> {
    let mut group = brace_argument(input)?.trim_start();
    let mut scripts = [None, None];
    while let Some(mark) = group.as_bytes().first() {
        let index = match mark {
            b'_' => 0,
            b'^' => 1,
            _ => return Err(ErrorKind::Argument),
        };
        if scripts[index].is_some() {
            return Err(if index == 0 {
                ErrorKind::DoubleSubscript
            } else {
                ErrorKind::DoubleSuperscript
            });
        }
        let start = group[1..].trim_start();
        group = start;
        let script = match argument(&mut group)? {
            Argument::Group(body) => body,
            Argument::Token(_) => &start[..start.len() - group.len()],
        };
        scripts[index] = Some(script);
        group = group.trim_start();
    }
    Ok(scripts.map(Option::unwrap_or_default))
}

pub fn fraction_delimiter(input: &mut &str) -> InnerResult<Option<char>> {
    let token = match argument(input)? {
        Argument::Token(t) => t,
        Argument::Group(mut s) => {
            if s.trim().is_empty() {
                return Ok(None);
            }
            let t = token(&mut s)?;
            if !s.trim().is_empty() {
                return Err(ErrorKind::Delimiter);
            }
            t
        }
    };
    token_to_delim(token)
        .map(|d| Some(d.0))
        .ok_or(ErrorKind::Delimiter)
}

pub fn delimiter(input: &mut &str) -> InnerResult<(char, DelimiterType)> {
    let maybe_delim = token(input)?;
    token_to_delim(maybe_delim).ok_or(ErrorKind::Delimiter)
}

pub fn futurelet_assignment<'a>(input: &mut &'a str) -> InnerResult<(&'a str, Token<'a>, &'a str)> {
    let control_sequence = control_sequence(input)?;

    let input_with_tokens = *input;

    let _ = token(input)?;
    let token = token(input)?;
    Ok((control_sequence, token, input_with_tokens))
}

pub fn let_assignment<'a>(input: &mut &'a str) -> InnerResult<(&'a str, Token<'a>)> {
    let control_sequence = control_sequence(input)?;
    if let Some(s) = input.trim_start().strip_prefix('=') {
        *input = s;
    }
    let token = token(input)?;
    Ok((control_sequence, token))
}

pub fn control_sequence<'a>(input: &mut &'a str) -> InnerResult<&'a str> {
    if let Some(rest) = input.strip_prefix('\\') {
        *input = rest;
        rhs_control_sequence(input)
    } else {
        input
            .chars()
            .next()
            .map_or(Err(ErrorKind::EmptyControlSequence), |_| {
                Err(ErrorKind::ControlSequence)
            })
    }
}

pub fn limit_modifiers(input: &mut &str, position: &mut crate::event::ScriptPosition) {
    use crate::event::ScriptPosition::*;
    while let Some(mut rest) = skip_trivia(input).strip_prefix('\\') {
        *position = match rhs_control_sequence(&mut rest) {
            Ok("limits") => AboveBelow,
            Ok("nolimits") => Right,
            Ok("displaylimits") => Movable,
            _ => break,
        };
        *input = rest;
    }
}

pub fn rhs_control_sequence<'a>(input: &mut &'a str) -> InnerResult<&'a str> {
    let len = match input.as_bytes().first() {
        Some(b) if b.is_ascii_alphabetic() => input
            .as_bytes()
            .iter()
            .position(|c| !c.is_ascii_alphabetic())
            .unwrap_or(input.len()),
        Some(_) => input.chars().next().unwrap().len_utf8(),
        None => return Err(ErrorKind::EmptyControlSequence),
    };

    let (control_sequence, rest) = input.split_at(len);
    *input = skip_trivia(rest);
    Ok(control_sequence)
}

pub fn glue(input: &mut &str) -> InnerResult<Glue> {
    let mut dimen = (dimension(input)?, None, None);
    if let Some(s) = input.trim_start().strip_prefix("plus") {
        *input = s;
        dimen.1 = Some(dimension(input)?);
    }
    if let Some(s) = input.trim_start().strip_prefix("minus") {
        *input = s;
        dimen.2 = Some(dimension(input)?);
    }
    Ok(dimen)
}

pub fn complete_glue(mut input: &str) -> InnerResult<Glue> {
    let result = glue(&mut input)?;
    if !skip_trivia(input).is_empty() {
        return Err(ErrorKind::DimensionArgument);
    }
    Ok(result)
}

pub fn glue_or_braced(input: &mut &str) -> InnerResult<Glue> {
    if skip_trivia(input).starts_with('{') {
        complete_glue(brace_argument(input)?)
    } else {
        glue(input)
    }
}

pub fn dimension(input: &mut &str) -> InnerResult<Dimension> {
    let number = floating_point(input)?;
    let unit = dimension_unit(input)?;
    Ok(Dimension::new(number, unit))
}

pub fn complete_dimension(mut input: &str) -> InnerResult<Dimension> {
    let result = dimension(&mut input)?;
    if !skip_trivia(input).is_empty() {
        return Err(ErrorKind::DimensionArgument);
    }
    Ok(result)
}

pub fn dimension_or_braced(input: &mut &str) -> InnerResult<Dimension> {
    if skip_trivia(input).starts_with('{') {
        complete_dimension(brace_argument(input)?)
    } else {
        dimension(input)
    }
}

pub fn dimension_unit(input: &mut &str) -> InnerResult<DimensionUnit> {
    *input = input.trim_start();
    let unit = input.get(0..2).ok_or(ErrorKind::DimensionUnit)?;
    let unit = match unit {
        "em" => DimensionUnit::Em,
        "ex" => DimensionUnit::Ex,
        "pt" => DimensionUnit::Pt,
        "pc" => DimensionUnit::Pc,
        "in" => DimensionUnit::In,
        "bp" => DimensionUnit::Bp,
        "cm" => DimensionUnit::Cm,
        "mm" => DimensionUnit::Mm,
        "dd" => DimensionUnit::Dd,
        "cc" => DimensionUnit::Cc,
        "sp" => DimensionUnit::Sp,
        "mu" => DimensionUnit::Mu,
        _ => return Err(ErrorKind::DimensionUnit),
    };

    *input = &input[2..];
    one_optional_space(input);

    Ok(unit)
}

#[cfg(test)]
pub fn integer(input: &mut &str) -> InnerResult<isize> {
    let signum = signs(input);

    let unsigned_int = unsigned_integer(input)?;

    Ok(isize::try_from(unsigned_int).map_err(|_| ErrorKind::Number)? * signum)
}

pub fn unsigned_integer(input: &mut &str) -> InnerResult<usize> {
    let next_char = input.chars().next().ok_or(ErrorKind::Number)?;
    if next_char.is_ascii_digit() {
        return digits(input, 10);
    }
    *input = &input[next_char.len_utf8()..];
    match next_char {
        '`' => {
            let mut next_byte = *input.as_bytes().first().ok_or(ErrorKind::Number)?;
            if next_byte == b'\\' {
                *input = &input[1..];
                next_byte = *input.as_bytes().first().ok_or(ErrorKind::Number)?;
            }
            if next_byte.is_ascii() {
                *input = &input[1..];
                Ok(next_byte as usize)
            } else {
                Err(ErrorKind::CharacterNumber)
            }
        }
        '\'' => digits(input, 8),
        '"' => digits(input, 16),
        _ => Err(ErrorKind::Number),
    }
}

fn signs(input: &mut &str) -> isize {
    let mut sign = 1;
    *input = input.trim_start_matches(|c: char| match c {
        '-' => {
            sign = -sign;
            true
        }
        '+' => true,
        _ => c.is_whitespace(),
    });
    sign
}

fn digits(input: &mut &str, radix: u32) -> InnerResult<usize> {
    let end = input
        .as_bytes()
        .iter()
        .take_while(|&&b| char::from(b).is_digit(radix))
        .count();
    let value = usize::from_str_radix(&input[..end], radix).map_err(|_| ErrorKind::Number)?;
    *input = &input[end..];
    one_optional_space(input);
    Ok(value)
}

pub fn floating_point(input: &mut &str) -> InnerResult<f32> {
    let signum = signs(input);

    let start = input.len();
    let mut number = 0.0f32;
    *input = input.trim_start_matches(|c: char| {
        if c.is_ascii_digit() {
            number = number * 10. + (c as u8 - b'0') as f32;
            true
        } else {
            false
        }
    });

    if let Some(stripped_decimal_point) = input.strip_prefix(|c| c == '.' || c == ',') {
        if input.len() == start
            && !stripped_decimal_point
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_digit)
        {
            return Err(ErrorKind::Number);
        }
        let mut decimal = 0.;
        let mut decimal_divisor = 1.;
        *input = stripped_decimal_point.trim_start_matches(|c: char| {
            if c.is_ascii_digit() {
                decimal = decimal * 10. + (c as u8 - b'0') as f32;
                decimal_divisor *= 10.;
                true
            } else {
                false
            }
        });
        number += decimal / decimal_divisor;
    }

    if input.len() == start || !number.is_finite() {
        return Err(ErrorKind::Number);
    }
    Ok(signum as f32 * number)
}

fn one_optional_space(input: &mut &str) {
    if let Some(rest) = input.strip_prefix(char::is_whitespace) {
        *input = rest;
    }
}

pub(super) fn skip_trivia(mut input: &str) -> &str {
    loop {
        if matches!(input.as_bytes().first(), Some(0..=32 | 128..=255)) {
            input = input.trim_start();
        }
        if !input.starts_with('%') {
            return input;
        }
        let Some((_, rest)) = input.split_once('\n') else {
            return &input[input.len()..];
        };
        input = rest;
    }
}

pub fn token<'a>(input: &mut &'a str) -> InnerResult<Token<'a>> {
    *input = skip_trivia(input);
    next_token(input)
}

pub(super) fn next_token<'a>(input: &mut &'a str) -> InnerResult<Token<'a>> {
    match input.chars().next() {
        Some('\\') => {
            let source = *input;
            *input = &input[1..];
            let name = rhs_control_sequence(input)?;
            Ok(Token::ControlSequence(&source[..1 + name.len()]))
        }
        Some(c) => {
            let context = *input;
            *input = &input[c.len_utf8()..];
            Ok(Token::Character(CharToken::from_str(context)))
        }
        None => Err(ErrorKind::Token),
    }
}

pub fn color(color: &str) -> Option<(u8, u8, u8)> {
    match color.strip_prefix('#') {
        Some(color) if color.len() == 6 && color.is_ascii() => {
            let r = u8::from_str_radix(&color[..2], 16).ok()?;
            let g = u8::from_str_radix(&color[2..4], 16).ok()?;
            let b = u8::from_str_radix(&color[4..], 16).ok()?;
            Some((r, g, b))
        }

        None => dvipsnames_color(color).or_else(|| primitive_color(color)),
        _ => None,
    }
}

pub fn horizontal_lines(content: &mut &str) -> Box<[Line]> {
    let mut horizontal_lines = Vec::new();
    while let Some((rest, line)) = content
        .trim_start()
        .strip_prefix("\\hline")
        .map(|rest| (rest, Line::Solid))
        .or_else(|| {
            content
                .trim_start()
                .strip_prefix("\\hdashline")
                .map(|rest| (rest, Line::Dashed))
        })
    {
        horizontal_lines.push(line);
        *content = rest;
    }

    horizontal_lines.into()
}

#[cfg(test)]
mod tests {
    use crate::{
        event::{Dimension, DimensionUnit, GroupingKind},
        parser::{lex, Token},
    };

    #[test]
    fn signs() {
        let mut input = "  +    +-   \\test";
        assert_eq!(lex::signs(&mut input), -1);
        assert_eq!(input, "\\test");
    }

    #[test]
    fn no_signs() {
        let mut input = "\\mycommand";
        assert_eq!(lex::signs(&mut input), 1);
        assert_eq!(input, "\\mycommand");
    }

    #[test]
    fn definition_texbook() {
        let mut input = "\\cs AB#1#2C$#3\\$ {#3{ab#1}#1 c##\\x #2}";

        let (cs, param, repl) = lex::definition(&mut input).unwrap();
        assert_eq!(cs, "cs");
        assert_eq!(param, "AB#1#2C$#3\\$ ");
        assert_eq!(repl, "#3{ab#1}#1 c##\\x #2");
        assert_eq!(input, "");
    }

    #[test]
    fn complex_definition() {
        let mut input = r"\foo #1\test#2#{##\####2#2 \{{\}} \{\{\{} 5 + 5 = 10";
        let (cs, param, repl) = lex::definition(&mut input).unwrap();

        assert_eq!(cs, "foo");
        assert_eq!(param, r"#1\test#2#");
        assert_eq!(repl, r"##\####2#2 \{{\}} \{\{\{");
        assert_eq!(input, " 5 + 5 = 10");
    }

    #[test]
    fn let_assignment() {
        let mut input = r"\foo = \bar";
        let (cs, token) = lex::let_assignment(&mut input).unwrap();

        assert_eq!(cs, "foo");
        assert_eq!(token, Token::ControlSequence(r"\bar"));
        assert_eq!(input, "");
    }

    #[test]
    fn futurelet_assignment() {
        let mut input = r"\foo\bar\baz blah";
        let (cs, token, rest) = lex::futurelet_assignment(&mut input).unwrap();

        assert_eq!(cs, "foo");
        assert_eq!(token, Token::ControlSequence(r"\baz"));
        assert_eq!(rest, r"\bar\baz blah");
    }

    #[test]
    fn dimension() {
        let mut input = "1.2pt";
        let dim = lex::dimension(&mut input).unwrap();

        assert_eq!(dim, Dimension::new(1.2, DimensionUnit::Pt));
        assert_eq!(input, "");
    }

    #[test]
    fn complex_glue() {
        let mut input = "1.2 pt plus 3.4pt minus 5.6pt nope";
        let glue = lex::glue(&mut input).unwrap();

        assert_eq!(
            glue,
            (
                Dimension::new(1.2, DimensionUnit::Pt),
                Some(Dimension::new(3.4, DimensionUnit::Pt)),
                Some(Dimension::new(5.6, DimensionUnit::Pt))
            )
        );
        assert_eq!(input, "nope");
    }

    #[test]
    fn dimension_or_braced_bare() {
        let mut input = "1em rest";
        let dim = lex::dimension_or_braced(&mut input).unwrap();
        assert_eq!(dim, Dimension::new(1.0, DimensionUnit::Em));
        assert_eq!(input, "rest");
    }

    #[test]
    fn dimension_or_braced_with_braces() {
        let mut input = "{1em} rest";
        let dim = lex::dimension_or_braced(&mut input).unwrap();
        assert_eq!(dim, Dimension::new(1.0, DimensionUnit::Em));
        assert_eq!(input, " rest");
    }

    #[test]
    fn glue_or_braced_with_braces() {
        let mut input = "{1.2pt plus 3pt minus 1pt} rest";
        let glue = lex::glue_or_braced(&mut input).unwrap();
        assert_eq!(
            glue,
            (
                Dimension::new(1.2, DimensionUnit::Pt),
                Some(Dimension::new(3.0, DimensionUnit::Pt)),
                Some(Dimension::new(1.0, DimensionUnit::Pt))
            )
        );
        assert_eq!(input, " rest");
    }

    #[test]
    fn numbers() {
        let mut input = "123 -\"AEF24 --'3475 `\\a -.47";
        assert_eq!(lex::integer(&mut input).unwrap(), 123);
        assert_eq!(lex::integer(&mut input).unwrap(), -716580);
        assert_eq!(lex::integer(&mut input).unwrap(), 1853);
        assert_eq!(lex::integer(&mut input).unwrap(), 97);
        assert_eq!(lex::floating_point(&mut input).unwrap(), -0.47);
        assert_eq!(input, "");
    }

    #[test]
    fn dvipsnames_colors() {
        assert_eq!(lex::color("Apricot"), Some((0xFB, 0xB9, 0x82)));
        assert_eq!(lex::color("Bittersweet"), Some((0xC0, 0x4F, 0x17)));
        assert_eq!(lex::color("BlueGreen"), Some((0x00, 0xB3, 0xB8)));
        assert_eq!(lex::color("WildStrawberry"), Some((0xEE, 0x29, 0x67)));
        assert_eq!(lex::color("YellowOrange"), Some((0xFA, 0xA2, 0x1A)));

        assert_eq!(lex::color("Blue"), Some((0x2D, 0x2F, 0x92)));
        assert_eq!(lex::color("blue"), Some((0, 0, 255)));

        assert_eq!(lex::color("#FBB982"), Some((0xFB, 0xB9, 0x82)));

        assert_eq!(lex::color("NotARealColor"), None);
    }

    #[test]
    fn group_content() {
        let mut input =
            "this { { is a test } to see if { the content parsing { of this } } } works }";
        let content = lex::group_content(&mut input, GroupingKind::Normal).unwrap();
        assert_eq!(
            content,
            "this { { is a test } to see if { the content parsing { of this } } } works "
        );
    }
}
