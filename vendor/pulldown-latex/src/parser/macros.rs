use std::{collections::HashMap, sync::Arc};

use crate::parser::{ErrorKind, InnerResult, Token};

use super::{lex, Argument};

#[derive(Debug, Default)]
pub(super) struct MacroContext<'input> {
    definitions: HashMap<&'input str, Arc<Definition<'input>>>,
    changes: Vec<Change<'input>>,
    pub(super) scope: usize,
}

#[derive(Debug)]
struct Change<'input> {
    scope: usize,
    name: &'input str,
    previous: Option<Arc<Definition<'input>>>,
}

pub(super) enum Expansion<'input> {
    Primitive(&'input str),
    Text(&'input str, usize),
}

impl<'input> MacroContext<'input> {
    fn bind(&mut self, name: &'input str, definition: Arc<Definition<'input>>) {
        let previous = self.definitions.insert(name, definition);
        if self.scope != 0 {
            self.changes.push(Change {
                scope: self.scope,
                name,
                previous,
            });
        }
    }

    pub(super) fn restore(&mut self, scope: usize) {
        while self
            .changes
            .last()
            .is_some_and(|change| change.scope == scope)
        {
            let change = self.changes.pop().unwrap();
            if let Some(previous) = change.previous {
                self.definitions.insert(change.name, previous);
            } else {
                self.definitions.remove(change.name);
            }
        }
    }

    pub(crate) fn define(
        &mut self,
        name: &'input str,
        mut parameter_text: &'input str,
        replacement_text: &'input str,
    ) -> InnerResult<()> {
        let last_param_brace_delimited = parameter_text.ends_with('#');
        if last_param_brace_delimited {
            parameter_text = &parameter_text[..parameter_text.len() - 1];
        }

        let mut parameters = parameter_text.split('#').enumerate();

        let prefix = parameters
            .next()
            .expect("split always yields at least one element")
            .1;
        let prefix = if prefix.is_empty() {
            None
        } else {
            Some(prefix)
        };

        let parameters: Vec<_> = parameters
            .map(|(i, arg)| -> InnerResult<Parameter> {
                if i > 9 {
                    return Err(ErrorKind::TooManyParams);
                }
                let mut chars = arg.chars();
                let param_index = chars
                    .next()
                    .and_then(|c| c.is_ascii_digit().then(|| c as u8 - b'0'))
                    .ok_or(ErrorKind::StandaloneHashSign)?;
                if param_index != i as u8 {
                    return Err(ErrorKind::IncorrectMacroParams(param_index, i as u8));
                }
                let suffix = chars.as_str();
                Ok(if suffix.is_empty() {
                    None
                } else {
                    Some(suffix)
                })
            })
            .collect::<InnerResult<Vec<_>>>()?;

        let replacement = parse_replacement_text(replacement_text, parameters.len() as u8)?;

        self.bind(
            name,
            Arc::new(Definition::Macro(MacroDef {
                prefix,
                last_param_brace_delimited,
                parameters,
                replacement,
            })),
        );
        Ok(())
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.definitions.contains_key(name)
    }

    pub(crate) fn assign(&mut self, name: &'input str, alias_for: Token<'input>) {
        let captured = match alias_for {
            Token::ControlSequence(source) => self.definitions.get(&source[1..]).cloned(),
            Token::Character(_) => None,
        };
        self.bind(
            name,
            captured.unwrap_or_else(|| Arc::new(Definition::Alias(alias_for))),
        );
    }

    pub(crate) fn insert_command(
        &mut self,
        name: &'input str,
        argument_count: u8,
        first_arg_default: Option<&'input str>,
        replacement: &'input str,
    ) -> InnerResult<()> {
        let replacement = parse_replacement_text(replacement, argument_count)?;
        self.bind(
            name,
            Arc::new(Definition::Command(CommandDef {
                argument_count,
                first_arg_default,
                replacement,
            })),
        );
        Ok(())
    }

    pub(super) fn resolve(
        &self,
        name: &'input str,
        input_rest: &'input str,
        storage: &'input bumpalo::Bump,
        remaining: usize,
        depth_available: impl FnOnce() -> bool,
    ) -> InnerResult<Expansion<'input>> {
        let Some(definition) = self.definitions.get(name) else {
            return Ok(Expansion::Primitive(name));
        };
        if let Definition::Alias(Token::ControlSequence(source)) = definition.as_ref() {
            return Ok(Expansion::Primitive(&source[1..]));
        }
        if remaining == 0 || !depth_available() {
            return Err(ErrorKind::MacroRecursionLimit);
        }
        let mut input_rest = input_rest;
        let original_length = input_rest.len();
        let mut arguments = [""; 9];
        let replacement = match definition.as_ref() {
            Definition::Macro(MacroDef {
                prefix,
                parameters,
                last_param_brace_delimited,
                replacement,
            }) => {
                if let Some(prefix) = prefix {
                    input_rest = input_rest
                        .strip_prefix(prefix)
                        .ok_or(ErrorKind::IncorrectMacroPrefix)?;
                }
                for (i, suffix) in parameters.iter().enumerate() {
                    let before_brace = *last_param_brace_delimited && i + 1 == parameters.len();
                    arguments[i] = if suffix.is_some() || before_brace {
                        lex::delimited_argument(
                            &mut input_rest,
                            suffix.unwrap_or(""),
                            before_brace,
                        )?
                    } else {
                        argument_source(&mut input_rest)?
                    };
                }
                if *last_param_brace_delimited && !input_rest.starts_with('{') {
                    return Err(ErrorKind::MacroSuffixNotFound);
                }
                replacement
            }
            Definition::Alias(token) => {
                return Ok(Expansion::Text(
                    expand_parts(
                        storage,
                        std::iter::once(token.source()),
                        input_rest,
                        remaining,
                    )?,
                    0,
                ));
            }
            Definition::Command(CommandDef {
                argument_count,
                first_arg_default,
                replacement,
            }) => {
                let mut slots = &mut arguments[..*argument_count as usize];
                if let Some(default) = first_arg_default {
                    slots[0] = lex::optional_argument(&mut input_rest)?.unwrap_or(default);
                    slots = &mut slots[1..];
                }
                for slot in slots {
                    *slot = argument_source(&mut input_rest)?;
                }
                replacement
            }
        };
        let parts = replacement.iter().map(|token| match token {
            ReplacementToken::String(s) => *s,
            ReplacementToken::Parameter(idx) => arguments[*idx as usize - 1],
        });
        Ok(Expansion::Text(
            expand_parts(storage, parts, input_rest, remaining)?,
            original_length - input_rest.len(),
        ))
    }
}

fn parse_replacement_text(
    replacement_text: &str,
    parameter_count: u8,
) -> InnerResult<Vec<ReplacementToken<'_>>> {
    let bytes = replacement_text.as_bytes();
    let mut tokens = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'%' => {
                i += bytes[i..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .unwrap_or(bytes.len() - i);
            }
            b'#' => {
                match bytes.get(i + 1) {
                    Some(b'#') => {
                        tokens.push(ReplacementToken::String(&replacement_text[start..=i]))
                    }
                    Some(d @ b'0'..=b'9') => {
                        let index = d - b'0';
                        if index == 0 || index > parameter_count {
                            return Err(ErrorKind::IncorrectReplacementParams(
                                index,
                                parameter_count,
                            ));
                        }
                        if start < i {
                            tokens.push(ReplacementToken::String(&replacement_text[start..i]));
                        }
                        tokens.push(ReplacementToken::Parameter(index));
                    }
                    _ => return Err(ErrorKind::StandaloneHashSign),
                }
                i += 2;
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < bytes.len() {
        tokens.push(ReplacementToken::String(&replacement_text[start..]));
    }
    Ok(tokens)
}

fn argument_source<'a>(input: &mut &'a str) -> InnerResult<&'a str> {
    Ok(match lex::argument(input)? {
        Argument::Token(token) => token.source(),
        Argument::Group(group) => group,
    })
}

fn expand_parts<'a, 'store>(
    storage: &'store bumpalo::Bump,
    parts: impl Iterator<Item = &'a str> + Clone,
    input_rest: &'a str,
    remaining: usize,
) -> InnerResult<&'store str> {
    let chunks = parts
        .chain(std::iter::once(input_rest))
        .filter(|s| !s.is_empty())
        .scan("", |previous, text| {
            let separate =
                text.as_bytes()[0].is_ascii_alphabetic() && lex::ends_in_control_word(previous);
            *previous = text;
            Some((separate, text))
        });
    let mut len = 0;
    for (separate, text) in chunks.clone() {
        len += text.len() + usize::from(separate);
        if len > remaining {
            return Err(ErrorKind::MacroRecursionLimit);
        }
    }
    let mut out = bumpalo::collections::String::with_capacity_in(len, storage);
    for (separate, text) in chunks {
        if separate {
            out.push(' ');
        }
        out.push_str(text);
    }
    Ok(out.into_bump_str())
}

#[derive(Debug)]
struct MacroDef<'a> {
    prefix: Option<&'a str>,
    parameters: Vec<Parameter<'a>>,
    last_param_brace_delimited: bool,
    replacement: Vec<ReplacementToken<'a>>,
}

#[derive(Debug)]
struct CommandDef<'a> {
    argument_count: u8,
    first_arg_default: Option<&'a str>,
    replacement: Vec<ReplacementToken<'a>>,
}

type Parameter<'a> = Option<&'a str>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReplacementToken<'a> {
    Parameter(u8),
    String(&'a str),
}

#[derive(Debug)]
enum Definition<'a> {
    Macro(MacroDef<'a>),
    Alias(Token<'a>),
    Command(CommandDef<'a>),
}

#[cfg(test)]
mod tests {
    use super::{MacroContext, ReplacementToken};

    #[test]
    fn expansion_budget_includes_inserted_separators() {
        let storage = bumpalo::Bump::new();
        let parts = [r"\alpha", ""].into_iter();
        assert!(super::expand_parts(&storage, parts.clone(), "x", 7).is_err());
        assert_eq!(
            super::expand_parts(&storage, parts, "x", 8).unwrap(),
            r"\alpha x"
        );
    }

    #[test]
    fn no_params() {
        let mut ctx = MacroContext::default();
        ctx.define("foo", "", "\\this {} is a ## test")
            .map_err(|e| eprintln!("{e}"))
            .unwrap();

        let def = match ctx.definitions["foo"].as_ref() {
            super::Definition::Macro(def) => def,
            _ => unreachable!(),
        };
        assert_eq!(def.prefix, None);
        assert!(def.parameters.is_empty());
        assert_eq!(
            &def.replacement
                .iter()
                .filter_map(|t| match t {
                    ReplacementToken::String(s) => Some(*s),
                    _ => None,
                })
                .collect::<String>(),
            "\\this {} is a # test"
        );
    }

    #[test]
    fn with_params() {
        let mut ctx = MacroContext::default();
        ctx.define("foo", "this#1test#2. should #", "\\this {} is a ## test#1")
            .map_err(|e| eprintln!("{e}"))
            .unwrap();

        let def = match ctx.definitions["foo"].as_ref() {
            super::Definition::Macro(def) => def,
            _ => unreachable!(),
        };
        assert_eq!(def.prefix, Some("this"));
        assert_eq!(def.parameters, vec![Some("test"), Some(". should ")]);
        assert!(def.last_param_brace_delimited);
        assert_eq!(
            def.replacement,
            vec![
                ReplacementToken::String("\\this {} is a #"),
                ReplacementToken::String(" test"),
                ReplacementToken::Parameter(1)
            ]
        );
    }

    #[test]
    fn texbook() {
        let mut ctx = MacroContext::default();
        ctx.define("cs", r"AB#1#2C$#3\$ ", r"#3{ab#1}#1 c##\x #2")
            .map_err(|e| eprintln!("{e}"))
            .unwrap();

        let def = match ctx.definitions["cs"].as_ref() {
            super::Definition::Macro(def) => def,
            _ => unreachable!(),
        };
        assert_eq!(def.prefix, Some("AB"));
        assert_eq!(def.parameters, vec![None, Some("C$"), Some(r"\$ ")]);
        assert_eq!(
            def.replacement,
            vec![
                ReplacementToken::Parameter(3),
                ReplacementToken::String(r"{ab"),
                ReplacementToken::Parameter(1),
                ReplacementToken::String(r"}"),
                ReplacementToken::Parameter(1),
                ReplacementToken::String(r" c#"),
                ReplacementToken::String(r"\x "),
                ReplacementToken::Parameter(2),
            ]
        );
    }

    #[test]
    fn brace_delim_no_text() {
        let mut ctx = MacroContext::default();
        ctx.define("foo", "#", "2 + 2 = 4")
            .map_err(|e| eprintln!("{e}"))
            .unwrap();

        let def = match ctx.definitions["foo"].as_ref() {
            super::Definition::Macro(def) => def,
            _ => unreachable!(),
        };
        assert_eq!(def.prefix, None);
        assert_eq!(def.parameters, vec![]);
        assert!(def.last_param_brace_delimited);
        assert_eq!(def.replacement, vec![ReplacementToken::String("2 + 2 = 4")]);
    }
}
