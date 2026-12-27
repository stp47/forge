use super::symbols::{binary, ordinary, relation};

use crate::event::{
    ColorChange as CC, ColorTarget as CT, ColumnAlignment, Content as C, DelimiterSize,
    DelimiterType, Dimension, DimensionUnit, EnvironmentFlow, Event as E, Font, Grouping as G,
    GroupingKind, RelationContent, ScriptPosition as SP, ScriptType as ST, StateChange as SC,
    Style as S, Visual as V,
};

use super::{
    lex,
    tables::{char_delimiter_map, is_binary, is_relation},
    AlignmentCount, Argument, CharToken, ErrorKind, InnerParser, InnerResult, Instruction as I,
    Token,
};

fn is_text_escape(c: char) -> bool {
    matches!(c, '%' | '&' | '$' | '#' | '_' | '{' | '}' | ' ')
}

fn text_content<'a>(text: &'a str, storage: &'a bumpalo::Bump) -> &'a str {
    let Some(start) = text.bytes().position(|b| matches!(b, b'\\' | b'%' | b'~')) else {
        return text;
    };
    let mut out = bumpalo::collections::String::with_capacity_in(text.len(), storage);
    out.push_str(&text[..start]);
    let mut chars = text[start..].chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(escaped) if is_text_escape(escaped) => out.push(escaped),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            },
            '%' => {
                chars.by_ref().find(|&c| c == '\n');
                chars = chars.as_str().trim_start_matches([' ', '\t']).chars();
            }
            '~' => out.push('\u{a0}'),
            _ => out.push(c),
        }
    }
    out.into_bump_str()
}

impl<'b, 'store> InnerParser<'b, 'store> {
    pub(super) fn handle_char_token(&mut self, token: CharToken<'store>) -> InnerResult<()> {
        let instruction = I::Event(match token.into() {
            '\\' | '%' => return Err(ErrorKind::Token),
            '_' | '^' => {
                if self.argument_depth != 0 {
                    return Err(ErrorKind::ScriptAsArgument);
                }
                self.buffer.push(I::Event(E::Begin(G::Normal)));
                self.content = token.as_str();
                E::End
            }
            '$' => return Err(ErrorKind::MathShift),
            '#' => return Err(ErrorKind::HashSign),
            '&' if self
                .state
                .allowed_alignment_count
                .as_deref()
                .is_some_and(AlignmentCount::can_increment)
                && self.argument_depth == 0 =>
            {
                self.state
                    .allowed_alignment_count
                    .as_mut()
                    .expect("we have checked that `allowed_alignment_count` is Some")
                    .increment();
                self.macro_context.restore(self.macro_context.scope);
                self.state.skip_scripts = true;
                E::EnvironmentFlow(EnvironmentFlow::Alignment)
            }
            '&' => return Err(ErrorKind::Alignment),
            '{' => return self.normal_group(GroupingKind::Normal),
            '}' => return Err(ErrorKind::UnbalancedGroup(None)),

            '~' => E::Content(C::Text("\u{a0}")),

            '0'..='9' => {
                let content = token.as_str();
                let len = if self.argument_depth != 0 {
                    1
                } else {
                    let bytes = content.as_bytes();
                    let mut len = 1;
                    while bytes.get(len).is_some_and(u8::is_ascii_digit) {
                        len += 1;
                    }
                    if bytes.get(len) == Some(&b'.')
                        && bytes.get(len + 1).is_some_and(u8::is_ascii_digit)
                    {
                        len += 2;
                        while bytes.get(len).is_some_and(u8::is_ascii_digit) {
                            len += 1;
                        }
                    }
                    len
                };
                let (number, rest) = content.split_at(len);
                self.content = rest;
                self.buffer.push(I::Event(E::Content(C::Number(number))));
                return Ok(());
            }

            '.' | ',' | ';' => E::Content(C::Punctuation(token.into())),
            '\'' => ordinary('′'),
            '-' => binary('−'),
            '*' => binary('∗'),
            c if is_binary(c) => binary(c),
            c if is_relation(c) => relation(c),
            c if char_delimiter_map(c).is_some() => {
                let (content, ty) = char_delimiter_map(c).unwrap();
                if ty == DelimiterType::Fence {
                    ordinary(content)
                } else {
                    E::Content(C::Delimiter {
                        content,
                        size: None,
                        ty,
                    })
                }
            }
            c => ordinary(c),
        });
        self.buffer.push(instruction);
        Ok(())
    }

    pub(super) fn handle_primitive(&mut self, control_sequence: &'store str) -> InnerResult<()> {
        let event = match control_sequence {
            "arccos" | "cos" | "csc" | "exp" | "ker" | "sinh" | "arcsin" | "cosh" | "deg"
            | "lg" | "ln" | "arctan" | "cot" | "hom" | "log" | "sec" | "tan" | "arg" | "coth"
            | "dim" | "sin" | "tanh" | "sgn" => E::Content(C::Function(control_sequence)),
            "lim" | "Pr" | "sup" | "max" | "inf" | "gcd" | "det" | "min" => {
                self.state.allow_script_modifiers = true;
                self.state.script_position = SP::Movable;
                E::Content(C::Function(control_sequence))
            }
            "liminf" => {
                self.state.allow_script_modifiers = true;
                self.state.script_position = SP::Movable;
                E::Content(C::Function("lim inf"))
            }
            "limsup" => {
                self.state.allow_script_modifiers = true;
                self.state.script_position = SP::Movable;
                E::Content(C::Function("lim sup"))
            }

            "operatorname" => {
                self.state.allow_script_modifiers = true;

                if let Some(rest) = self.content.strip_prefix('*') {
                    self.content = rest;
                    self.state.script_position = SP::Movable;
                }
                let argument = lex::argument(&mut self.content)?;
                match argument {
                    Argument::Token(Token::ControlSequence(_)) => {
                        return Err(ErrorKind::ControlSequenceAsArgument)
                    }
                    Argument::Token(Token::Character(char_)) => {
                        E::Content(C::Function(char_.first()))
                    }
                    Argument::Group(content) => E::Content(C::Function(content)),
                }
            }
            "bmod" | "mod" => E::Content(C::Function("mod")),
            "pmod" => {
                let argument = lex::argument(&mut self.content)?;
                self.buffer.extend([
                    I::Event(E::Begin(G::Normal)),
                    I::Event(E::Space {
                        width: Some(Dimension::new(1., DimensionUnit::Em)),
                        height: None,
                        depth: None,
                    }),
                    I::Event(E::Content(C::Delimiter {
                        content: '(',
                        size: None,
                        ty: DelimiterType::Open,
                    })),
                    I::Event(E::Content(C::Function("mod"))),
                ]);
                self.handle_argument(argument)?;
                self.buffer.extend([
                    I::Event(E::Content(C::Delimiter {
                        content: ')',
                        size: None,
                        ty: DelimiterType::Close,
                    })),
                    I::Event(E::End),
                ]);
                return Ok(());
            }

            "mathord" => return self.atom_group(AtomClass::Ord),
            "mathop" => {
                self.state.allow_script_modifiers = true;
                self.state.script_position = SP::Movable;
                return self.atom_group(AtomClass::Op);
            }
            "mathbin" => return self.atom_group(AtomClass::Bin),
            "mathrel" => return self.atom_group(AtomClass::Rel),
            "mathopen" => return self.atom_group(AtomClass::Open),
            "mathclose" => return self.atom_group(AtomClass::Close),
            "mathpunct" => return self.atom_group(AtomClass::Punct),
            "mathinner" => return self.atom_group(AtomClass::Inner),

            "dots" => {
                if self.content.trim_start().starts_with(['.', ',']) {
                    ordinary('…')
                } else {
                    ordinary('⋯')
                }
            }

            "bf" => self.font_change(Font::Bold),
            "cal" => self.font_change(Font::Script),
            "it" => self.font_change(Font::Italic),
            "rm" => self.font_change(Font::UpRight),
            "sf" => self.font_change(Font::SansSerif),
            "tt" => self.font_change(Font::Monospace),

            "mathbf" | "symbf" | "mathbfup" | "symbfup" => {
                return self.font_group(Some(Font::Bold))
            }
            "boldsymbol" => return self.font_group(Some(Font::BoldSymbol)),

            "mathcal" | "symcal" | "mathscr" | "symscr" => {
                return self.font_group(Some(Font::Script))
            }
            "mathit" | "symit" => return self.font_group(Some(Font::Italic)),
            "mathrm" | "symrm" | "mathup" | "symup" => return self.font_group(Some(Font::UpRight)),
            "mathsf" | "symsf" | "mathsfup" | "symsfup" => {
                return self.font_group(Some(Font::SansSerif))
            }
            "mathtt" | "symtt" => return self.font_group(Some(Font::Monospace)),
            "mathbb" | "symbb" => return self.font_group(Some(Font::DoubleStruck)),
            "mathbbit" | "symbbit" => return self.font_group(Some(Font::DoubleStruckItalic)),
            "mathfrak" | "symfrak" => return self.font_group(Some(Font::Fraktur)),
            "mathbfcal" | "symbfcal" => return self.font_group(Some(Font::BoldScript)),
            "mathsfit" | "symsfit" => return self.font_group(Some(Font::SansSerifItalic)),
            "mathbfit" | "symbfit" => return self.font_group(Some(Font::BoldItalic)),
            "mathbffrak" | "symbffrak" => return self.font_group(Some(Font::BoldFraktur)),
            "mathbfsfup" | "symbfsfup" => return self.font_group(Some(Font::BoldSansSerif)),
            "mathbfsfit" | "symbfsfit" => return self.font_group(Some(Font::SansSerifBoldItalic)),
            "mathnormal" | "symnormal" => return self.font_group(None),

            "displaystyle" => self.style_change(S::Display),
            "textstyle" => self.style_change(S::Text),
            "scriptstyle" => self.style_change(S::Script),
            "scriptscriptstyle" => self.style_change(S::ScriptScript),

            "color" => {
                let Argument::Group(color) = lex::argument(&mut self.content)? else {
                    return Err(ErrorKind::Argument);
                };
                self.state.skip_scripts = true;

                let color = lex::color(color).ok_or(ErrorKind::UnknownColor)?;
                E::StateChange(SC::Color(CC {
                    color,
                    target: CT::Text,
                }))
            }
            "textcolor" => {
                let str = &mut self.content;
                let Argument::Group(color) = lex::argument(str)? else {
                    return Err(ErrorKind::Argument);
                };

                let color = lex::color(color).ok_or(ErrorKind::UnknownColor)?;
                let modified = lex::argument(str)?;

                self.buffer.extend([
                    I::Event(E::Begin(G::Normal)),
                    I::Event(E::StateChange(SC::Color(CC {
                        color,
                        target: CT::Text,
                    }))),
                ]);
                self.handle_argument(modified)?;
                E::End
            }
            "colorbox" => {
                let Argument::Group(color) = lex::argument(&mut self.content)? else {
                    return Err(ErrorKind::Argument);
                };

                let color = lex::color(color).ok_or(ErrorKind::UnknownColor)?;
                self.buffer.extend([
                    I::Event(E::Begin(G::Normal)),
                    I::Event(E::StateChange(SC::Color(CC {
                        color,
                        target: CT::Background,
                    }))),
                ]);
                self.text_argument(None)?;
                E::End
            }
            "fcolorbox" => {
                let str = &mut self.content;
                let Argument::Group(frame_color) = lex::argument(str)? else {
                    return Err(ErrorKind::Argument);
                };
                let Argument::Group(background_color) = lex::argument(str)? else {
                    return Err(ErrorKind::Argument);
                };

                let frame_color = lex::color(frame_color).ok_or(ErrorKind::UnknownColor)?;
                let background_color =
                    lex::color(background_color).ok_or(ErrorKind::UnknownColor)?;
                self.buffer.extend([
                    I::Event(E::Begin(G::Normal)),
                    I::Event(E::StateChange(SC::Color(CC {
                        color: frame_color,
                        target: CT::Border,
                    }))),
                    I::Event(E::StateChange(SC::Color(CC {
                        color: background_color,
                        target: CT::Background,
                    }))),
                ]);
                self.text_argument(None)?;
                E::End
            }

            "big" | "bigl" | "bigr" | "bigm" => return self.sized_delim(DelimiterSize::Big),
            "Big" | "Bigl" | "Bigr" | "Bigm" => return self.sized_delim(DelimiterSize::BIG),
            "bigg" | "biggl" | "biggr" | "biggm" => return self.sized_delim(DelimiterSize::Bigg),
            "Bigg" | "Biggl" | "Biggr" | "Biggm" => return self.sized_delim(DelimiterSize::BIGG),

            "left" => {
                let curr_str = &mut self.content;
                let opening = if let Some(rest) = curr_str.strip_prefix('.') {
                    *curr_str = rest;
                    None
                } else {
                    Some(lex::delimiter(curr_str)?.0)
                };

                let curr_str = &mut self.content;
                let group_content = lex::group_content(curr_str, GroupingKind::LeftRight)?;
                *curr_str = lex::skip_trivia(curr_str);
                let closing = if let Some(rest) = curr_str.strip_prefix('.') {
                    *curr_str = rest;
                    None
                } else {
                    Some(lex::delimiter(curr_str)?.0)
                };

                self.buffer.extend([
                    I::Event(E::Begin(G::LeftRight(opening, closing))),
                    I::SubGroup {
                        content: group_content,
                        allowed_alignment_count: None,
                    },
                    I::Event(E::End),
                ]);

                return Ok(());
            }

            "middle" => {
                let delimiter = lex::delimiter(&mut self.content)?;
                E::Content(C::Delimiter {
                    content: delimiter.0,
                    size: None,
                    ty: DelimiterType::Fence,
                })
            }
            "right" => {
                return Err(ErrorKind::UnbalancedGroup(None));
            }

            "sum" => self.large_op('∑', true),
            "prod" => self.large_op('∏', true),
            "coprod" => self.large_op('∐', true),
            "bigvee" => self.large_op('⋁', true),
            "bigwedge" => self.large_op('⋀', true),
            "bigcup" => self.large_op('⋃', true),
            "bigcap" => self.large_op('⋂', true),
            "biguplus" => self.large_op('⨄', true),
            "bigoplus" => self.large_op('⨁', true),
            "bigotimes" => self.large_op('⨂', true),
            "bigodot" => self.large_op('⨀', true),
            "bigsqcup" => self.large_op('⨆', true),
            "bigsqcap" => self.large_op('⨅', true),
            "bigtimes" => self.large_op('⨉', true),
            "intop" => self.large_op('∫', true),

            "int" => self.large_op('∫', false),
            "iint" => self.large_op('∬', false),
            "iiint" => self.large_op('∭', false),
            "smallint" => {
                self.state.allow_script_modifiers = true;
                E::Content(C::LargeOp {
                    content: '∫',
                    small: true,
                })
            }
            "iiiint" => self.large_op('⨌', false),
            "intcap" => self.large_op('⨙', false),
            "intcup" => self.large_op('⨚', false),
            "oint" => self.large_op('∮', false),
            "varointclockwise" => self.large_op('∲', false),
            "intclockwise" => self.large_op('∱', false),
            "oiint" => self.large_op('∯', false),
            "pointint" => self.large_op('⨕', false),
            "rppolint" => self.large_op('⨒', false),
            "scpolint" => self.large_op('⨓', false),
            "oiiint" => self.large_op('∰', false),
            "intlarhk" => self.large_op('⨗', false),
            "sqint" => self.large_op('⨖', false),
            "intx" => self.large_op('⨘', false),
            "intbar" => self.large_op('⨍', false),
            "intBar" => self.large_op('⨎', false),
            "fint" => self.large_op('⨏', false),

            "acute" => return self.accent('´', false),
            "bar" => return self.accent('‾', false),
            "underbar" | "underline" => return self.underscript('\u{0332}'),
            "breve" => return self.accent('˘', false),
            "check" => return self.accent('ˇ', false),
            "dot" => return self.accent('˙', false),
            "ddot" => return self.accent('¨', false),
            "grave" => return self.accent('`', false),
            "hat" => return self.accent('^', false),
            "tilde" => return self.accent('~', false),
            "vec" => return self.accent('→', false),
            "mathring" => return self.accent('˚', false),

            "overleftarrow" => return self.accent('←', true),
            "underleftarrow" => return self.underscript('←'),
            "overrightarrow" => return self.accent('→', true),
            "Overrightarrow" => return self.accent('⇒', true),
            "underrightarrow" => return self.underscript('→'),
            "overleftrightarrow" => return self.accent('↔', true),
            "underleftrightarrow" => return self.underscript('↔'),
            "overleftharpoon" => return self.accent('↼', true),
            "overrightharpoon" => return self.accent('⇀', true),

            "widecheck" => return self.accent('ˇ', true),
            "widehat" => return self.accent('\u{0302}', true),
            "widetilde" => return self.accent('~', true),
            "wideparen" | "overparen" => return self.accent('⏜', true),

            "overgroup" => {
                self.state.script_position = SP::AboveBelow;
                return self.accent('⏠', true);
            }
            "undergroup" => {
                self.state.script_position = SP::AboveBelow;
                return self.underscript('⏡');
            }
            "overbrace" => {
                self.state.script_position = SP::AboveBelow;
                return self.accent('⏞', true);
            }
            "underbrace" => {
                self.state.script_position = SP::AboveBelow;
                return self.underscript('⏟');
            }
            "underparen" => {
                self.state.script_position = SP::AboveBelow;
                return self.underscript('⏝');
            }
            "overbracket" => {
                self.state.script_position = SP::AboveBelow;
                return self.accent('⎴', true);
            }
            "underbracket" => {
                self.state.script_position = SP::AboveBelow;
                return self.underscript('⎵');
            }

            "," | "thinspace" => E::Space {
                width: Some(Dimension::new(3. / 18., DimensionUnit::Em)),
                height: None,
                depth: None,
            },
            ">" | ":" | "medspace" => E::Space {
                width: Some(Dimension::new(4. / 18., DimensionUnit::Em)),
                height: None,
                depth: None,
            },
            ";" | "thickspace" => E::Space {
                width: Some(Dimension::new(5. / 18., DimensionUnit::Em)),
                height: None,
                depth: None,
            },
            "enspace" => E::Space {
                width: Some(Dimension::new(0.5, DimensionUnit::Em)),
                height: None,
                depth: None,
            },
            "quad" => E::Space {
                width: Some(Dimension::new(1., DimensionUnit::Em)),
                height: None,
                depth: None,
            },
            "qquad" => E::Space {
                width: Some(Dimension::new(2., DimensionUnit::Em)),
                height: None,
                depth: None,
            },
            "mathstrut" => E::Space {
                width: None,
                height: Some(Dimension::new(0.7, DimensionUnit::Em)),
                depth: None,
            },
            "strut" => E::Space {
                width: None,
                height: Some(Dimension::new(1.0, DimensionUnit::Em)),
                depth: None,
            },
            "~" | "nobreakspace" => E::Content(C::Text("\u{a0}")),

            "kern" => {
                let dimension = lex::dimension_or_braced(&mut self.content)?;
                E::Space {
                    width: Some(dimension),
                    height: None,
                    depth: None,
                }
            }
            "hskip" => {
                let glue = lex::glue_or_braced(&mut self.content)?;
                E::Space {
                    width: Some(glue.0),
                    height: None,
                    depth: None,
                }
            }
            "mkern" => {
                let dimension = lex::dimension_or_braced(&mut self.content)?;
                if dimension.unit == DimensionUnit::Mu {
                    E::Space {
                        width: Some(dimension),
                        height: None,
                        depth: None,
                    }
                } else {
                    return Err(ErrorKind::MathUnit);
                }
            }
            "mskip" => {
                let glue = lex::glue_or_braced(&mut self.content)?;
                if glue.0.unit == DimensionUnit::Mu
                    && glue
                        .1
                        .map_or(true, |Dimension { unit, .. }| unit == DimensionUnit::Mu)
                    && glue
                        .2
                        .map_or(true, |Dimension { unit, .. }| unit == DimensionUnit::Mu)
                {
                    E::Space {
                        width: Some(glue.0),
                        height: None,
                        depth: None,
                    }
                } else {
                    return Err(ErrorKind::MathUnit);
                }
            }
            "hspace" => {
                let argument = lex::brace_argument(&mut self.content)?;
                let glue = lex::complete_glue(argument)?;
                E::Space {
                    width: Some(glue.0),
                    height: None,
                    depth: None,
                }
            }

            "Space" => {
                let mut read = || lex::complete_dimension(lex::brace_argument(&mut self.content)?);
                let width = read()?;
                let height = read()?;
                let depth = read()?;
                E::Space {
                    width: Some(width),
                    height: Some(height),
                    depth: Some(depth),
                }
            }

            "!" | "negthinspace" => E::Space {
                width: Some(Dimension::new(-3. / 18., DimensionUnit::Em)),
                height: None,
                depth: None,
            },
            "negmedspace" => E::Space {
                width: Some(Dimension::new(-4. / 18., DimensionUnit::Em)),
                height: None,
                depth: None,
            },
            "negthickspace" => E::Space {
                width: Some(Dimension::new(-5. / 18., DimensionUnit::Em)),
                height: None,
                depth: None,
            },

            "smallsetminus" => E::Content(C::BinaryOp {
                content: '∖',
                small: false,
            }),

            "shortmid" => E::Content(C::Relation {
                content: RelationContent::single_char('∣'),
                small: true,
            }),
            "shortparallel" => E::Content(C::Relation {
                content: RelationContent::single_char('∥'),
                small: true,
            }),
            "smallsmile" => E::Content(C::Relation {
                content: RelationContent::single_char('⌣'),
                small: true,
            }),

            "nshortmid" => E::Content(C::Relation {
                content: RelationContent::single_char('∤'),
                small: true,
            }),
            "nshortparallel" => E::Content(C::Relation {
                content: RelationContent::single_char('∦'),
                small: true,
            }),

            "xleftarrow" | "xrightarrow" => {
                let arrow = if control_sequence == "xleftarrow" {
                    '←'
                } else {
                    '→'
                };
                let below = lex::optional_argument(&mut self.content)?;
                let above = lex::argument(&mut self.content)?;
                self.buffer.extend([
                    I::Event(E::Script {
                        ty: if below.is_some() {
                            ST::SubSuperscript
                        } else {
                            ST::Superscript
                        },
                        position: SP::AboveBelow,
                    }),
                    I::Event(relation(arrow)),
                ]);
                if let Some(below) = below {
                    self.handle_argument(Argument::Group(below))?;
                }
                self.handle_argument(above)?;
                return Ok(());
            }

            "frac" => {
                return self.fraction_like(None, None, None, None);
            }

            "genfrac" => {
                let str = &mut self.content;
                let ldelim = lex::fraction_delimiter(str)?;
                let rdelim = lex::fraction_delimiter(str)?;
                let bar_size = match lex::brace_argument(str)? {
                    "" => None,
                    group => Some(lex::complete_dimension(group)?),
                };
                let display_style_argument = lex::argument(str)?;
                let display_style = match display_style_argument {
                    Argument::Token(t) => match t {
                        Token::ControlSequence(_) => return Err(ErrorKind::Argument),
                        Token::Character(c) => Some(match c.into() {
                            '0' => S::Display,
                            '1' => S::Text,
                            '2' => S::Script,
                            '3' => S::ScriptScript,
                            _ => return Err(ErrorKind::Argument),
                        }),
                    },
                    Argument::Group(group) => match group {
                        "0" => Some(S::Display),
                        "1" => Some(S::Text),
                        "2" => Some(S::Script),
                        "3" => Some(S::ScriptScript),
                        "" => None,
                        _ => return Err(ErrorKind::Argument),
                    },
                };

                self.fraction_like(ldelim, rdelim, bar_size, display_style)?;

                return Ok(());
            }
            "cfrac" | "dfrac" => {
                self.fraction_like(None, None, None, Some(S::Display))?;
                return Ok(());
            }
            "tfrac" => {
                self.fraction_like(None, None, None, Some(S::Text))?;
                return Ok(());
            }
            "binom" => {
                self.fraction_like(
                    Some('('),
                    Some(')'),
                    Some(Dimension::new(0., DimensionUnit::Em)),
                    None,
                )?;
                return Ok(());
            }
            "dbinom" => {
                self.fraction_like(
                    Some('('),
                    Some(')'),
                    Some(Dimension::new(0., DimensionUnit::Em)),
                    Some(S::Display),
                )?;
                return Ok(());
            }
            "tbinom" => {
                self.fraction_like(
                    Some('('),
                    Some(')'),
                    Some(Dimension::new(0., DimensionUnit::Em)),
                    Some(S::Text),
                )?;
                return Ok(());
            }
            "overset" | "stackrel" | "underset" | "buildrel" => {
                let script = if control_sequence == "buildrel" {
                    Argument::Group(lex::delimited_argument(&mut self.content, r"\over", false)?)
                } else {
                    lex::argument(&mut self.content)?
                };
                self.buffer.push(I::Event(E::Script {
                    ty: if control_sequence == "underset" {
                        ST::Subscript
                    } else {
                        ST::Superscript
                    },
                    position: SP::AboveBelow,
                }));
                let start = self.buffer.len();
                self.handle_argument(script)?;
                let mid = self.buffer.len();
                let base = lex::argument(&mut self.content)?;
                self.handle_argument(base)?;
                self.buffer[start..].rotate_left(mid - start);
                return Ok(());
            }
            "substack" => {
                let content = lex::brace_argument(&mut self.content)?;
                self.buffer.push(I::Event(E::Begin(G::SubArray {
                    alignment: ColumnAlignment::Center,
                })));
                self.buffer.push(I::SubGroup {
                    content,
                    allowed_alignment_count: Some(AlignmentCount::new(0)),
                });
                self.buffer.push(I::Event(E::End));
                return Ok(());
            }
            "sideset" => {
                self.state.allow_script_modifiers = true;
                self.state.script_position = SP::Movable;
                let left = lex::side_scripts(&mut self.content)?;
                let right = lex::side_scripts(&mut self.content)?;
                let base = lex::argument(&mut self.content)?;
                self.buffer.push(I::Event(E::Visual(V::SideSet)));
                self.handle_argument(base)?;
                for script in right.into_iter().chain(left) {
                    self.handle_argument(Argument::Group(script))?;
                }
                return Ok(());
            }

            "sqrt" => {
                if let Some(index) = lex::optional_argument(&mut self.content)? {
                    self.buffer.push(I::Event(E::Visual(V::Root)));
                    let arg = lex::argument(&mut self.content)?;
                    self.handle_argument(arg)?;
                    self.handle_argument(Argument::Group(index))?;
                } else {
                    self.buffer.push(I::Event(E::Visual(V::SquareRoot)));
                    let arg = lex::argument(&mut self.content)?;
                    self.handle_argument(arg)?;
                }
                return Ok(());
            }
            "surd" => {
                self.buffer.extend([
                    I::Event(E::Visual(V::SquareRoot)),
                    I::Event(E::Space {
                        width: Some(Dimension::new(0., DimensionUnit::Em)),
                        height: Some(Dimension::new(0.7, DimensionUnit::Em)),
                        depth: None,
                    }),
                ]);
                return Ok(());
            }

            "#" | "%" | "&" | "$" | "_" => ordinary(
                control_sequence
                    .chars()
                    .next()
                    .expect("the control sequence contains one of the matched characters"),
            ),
            "text" => return self.text_argument(None),

            "textrm" => return self.text_argument(Some(Font::UpRight)),
            "textbf" => return self.text_argument(Some(Font::Bold)),
            "textit" => return self.text_argument(Some(Font::Italic)),
            "textsf" => return self.text_argument(Some(Font::SansSerif)),
            "texttt" => return self.text_argument(Some(Font::Monospace)),

            "boxed" => {
                self.buffer.extend([
                    I::Event(E::Visual(V::Boxed)),
                    I::Event(E::Begin(G::Normal)),
                    I::Event(E::StateChange(SC::Style(S::Display))),
                ]);
                let argument = lex::argument(&mut self.content)?;
                self.handle_argument(argument)?;
                self.buffer.push(I::Event(E::End));
                return Ok(());
            }
            "not" | "cancel" | "overline" => {
                let visual = match control_sequence {
                    "not" => V::Negation,
                    "cancel" => V::Cancel,
                    _ => V::Overline,
                };
                self.buffer.push(I::Event(E::Visual(visual)));
                let argument = lex::argument(&mut self.content)?;
                self.handle_argument(argument)?;
                return Ok(());
            }
            "char" => {
                let number = lex::unsigned_integer(&mut self.content)?;
                if number > 255 {
                    return Err(ErrorKind::InvalidCharNumber);
                }
                E::Content(C::Ordinary {
                    content: char::from_u32(number as u32)
                        .expect("the number is a valid char since it is less than 256"),
                    stretchy: false,
                })
            }
            "relax" => {
                return if self.argument_depth != 0 {
                    Err(ErrorKind::Relax)
                } else {
                    Ok(())
                }
            }

            "begingroup" => return self.normal_group(GroupingKind::BeginEnd),
            "endgroup" => return Err(ErrorKind::UnbalancedGroup(None)),

            "begin" => return self.begin_environment(),
            "end" => return Err(ErrorKind::UnbalancedGroup(None)),
            "\\" | "cr"
                if self.state.allowed_alignment_count.is_some() && self.argument_depth == 0 =>
            {
                self.state.allowed_alignment_count.as_mut().unwrap().reset();
                let additional_space = lex::optional_argument(&mut self.content)?
                    .map(lex::complete_dimension)
                    .transpose()?;
                self.macro_context.restore(self.macro_context.scope);
                self.state.skip_scripts = true;
                let horizontal_lines = lex::horizontal_lines(&mut self.content);
                E::EnvironmentFlow(EnvironmentFlow::NewLine {
                    spacing: additional_space,
                    horizontal_lines,
                })
            }
            "\\" | "cr" => return Err(ErrorKind::NewLine),

            c if c.starts_with(char::is_whitespace) => E::Content(C::Text("\u{a0}")),

            "def" => {
                let (cs, parameter_text, replacement_text) = lex::definition(&mut self.content)?;
                self.state.skip_scripts = true;
                return self
                    .macro_context
                    .define(cs, parameter_text, replacement_text);
            }
            "let" => {
                let (cs, token) = lex::let_assignment(&mut self.content)?;
                self.state.skip_scripts = true;
                self.macro_context.assign(cs, token);
                return Ok(());
            }
            "futurelet" => {
                let (cs, token, rest) = lex::futurelet_assignment(&mut self.content)?;
                self.state.skip_scripts = true;
                self.macro_context.assign(cs, token);
                self.content = rest;

                return Ok(());
            }
            "newcommand" => return self.new_command(Some(false)),
            "renewcommand" => return self.new_command(Some(true)),
            "providecommand" => return self.new_command(None),
            _ => super::symbols::lookup(control_sequence).ok_or(ErrorKind::UnknownPrimitive)?,
        };
        self.buffer.push(I::Event(event));
        Ok(())
    }

    fn normal_group(&mut self, kind: GroupingKind) -> InnerResult<()> {
        let content = lex::group_content(&mut self.content, kind)?;
        self.buffer.extend([
            I::Event(E::Begin(G::Normal)),
            I::SubGroup {
                content,
                allowed_alignment_count: None,
            },
            I::Event(E::End),
        ]);
        Ok(())
    }

    fn sized_delim(&mut self, size: DelimiterSize) -> InnerResult<()> {
        let current = &mut self.content;
        let (content, ty) = lex::delimiter(current)?;
        self.buffer.push(I::Event(E::Content(C::Delimiter {
            content,
            size: Some(size),
            ty,
        })));
        Ok(())
    }

    fn atom_group(&mut self, class: AtomClass) -> InnerResult<()> {
        let argument = lex::argument(&mut self.content)?;

        let single_char: Option<char> = match argument {
            Argument::Token(Token::Character(char_)) => Some(char_.into()),
            Argument::Group(s) => {
                let s = s.trim();
                let mut chars = s.chars();
                let first = chars.next();
                match (first, chars.next()) {
                    (Some(c), None) => Some(c),
                    _ => None,
                }
            }
            Argument::Token(Token::ControlSequence(_)) => None,
        };

        if let Some(c) = single_char {
            let event = match class {
                AtomClass::Ord => ordinary(c),
                AtomClass::Op => E::Content(C::LargeOp {
                    content: c,
                    small: false,
                }),
                AtomClass::Bin => binary(c),
                AtomClass::Rel => relation(c),
                AtomClass::Open => E::Content(C::Delimiter {
                    content: c,
                    size: None,
                    ty: DelimiterType::Open,
                }),
                AtomClass::Close => E::Content(C::Delimiter {
                    content: c,
                    size: None,
                    ty: DelimiterType::Close,
                }),
                AtomClass::Punct => E::Content(C::Punctuation(c)),
                AtomClass::Inner => ordinary(c),
            };
            self.buffer.push(I::Event(event));
            return Ok(());
        }

        if matches!(class, AtomClass::Op) {
            if let Argument::Group(content) = argument {
                self.buffer.push(I::Event(E::Content(C::Function(content))));
                return Ok(());
            }
        }

        self.buffer.push(I::Event(E::Begin(G::Normal)));
        self.handle_argument(argument)?;
        self.buffer.push(I::Event(E::End));
        Ok(())
    }

    fn font_group(&mut self, font: Option<Font>) -> InnerResult<()> {
        let argument = lex::argument(&mut self.content)?;
        self.buffer.extend([
            I::Event(E::Begin(G::Normal)),
            I::Event(E::StateChange(SC::Font(font))),
        ]);
        match argument {
            Argument::Token(_) => self.handle_argument(argument)?,
            Argument::Group(group) => {
                self.buffer.push(I::SubGroup {
                    content: group,
                    allowed_alignment_count: None,
                });
            }
        }
        self.buffer.push(I::Event(E::End));
        Ok(())
    }

    fn accent(&mut self, accent: char, stretchy: bool) -> InnerResult<()> {
        let argument = lex::argument(&mut self.content)?;
        self.buffer.push(I::Event(E::Script {
            ty: ST::Superscript,
            position: SP::AboveBelow,
        }));
        self.handle_argument(argument)?;
        self.buffer.push(I::Event(E::Content(C::Ordinary {
            content: accent,
            stretchy,
        })));
        Ok(())
    }

    fn underscript(&mut self, content: char) -> InnerResult<()> {
        let argument = lex::argument(&mut self.content)?;
        self.buffer.push(I::Event(E::Script {
            ty: ST::Subscript,
            position: SP::AboveBelow,
        }));
        self.handle_argument(argument)?;
        self.buffer.push(I::Event(E::Content(C::Ordinary {
            content,
            stretchy: true,
        })));

        Ok(())
    }

    fn large_op(&mut self, op: char, movable: bool) -> E<'store> {
        self.state.allow_script_modifiers = true;
        self.state.script_position = if movable { SP::Movable } else { SP::Right };
        E::Content(C::LargeOp {
            content: op,
            small: false,
        })
    }

    fn font_change(&mut self, font: Font) -> E<'store> {
        self.state.skip_scripts = true;
        E::StateChange(SC::Font(Some(font)))
    }

    fn style_change(&mut self, style: S) -> E<'store> {
        self.state.skip_scripts = true;
        E::StateChange(SC::Style(style))
    }

    fn text_argument(&mut self, font: Option<Font>) -> InnerResult<()> {
        let argument = lex::argument(&mut self.content)?;
        let text = match argument {
            Argument::Token(Token::Character(c)) => c.first(),
            Argument::Group(inner) => text_content(inner, self.storage),
            Argument::Token(Token::ControlSequence(source))
                if source.len() == 2 && is_text_escape(source.as_bytes()[1] as char) =>
            {
                &source[1..]
            }
            _ => return Err(ErrorKind::ControlSequenceAsArgument),
        };
        if let Some(font) = font {
            self.buffer.extend([
                I::Event(E::Begin(G::Normal)),
                I::Event(E::StateChange(SC::Font(Some(font)))),
                I::Event(E::Content(C::Text(text))),
                I::Event(E::End),
            ]);
        } else {
            self.buffer.push(I::Event(E::Content(C::Text(text))));
        }
        Ok(())
    }

    fn fraction_like(
        &mut self,
        open: Option<char>,
        close: Option<char>,
        bar_size: Option<Dimension>,
        style: Option<S>,
    ) -> InnerResult<()> {
        let open_close_group = open.is_some() || close.is_some();
        if open_close_group {
            self.buffer
                .push(I::Event(E::Begin(G::LeftRight(open, close))));
        }
        if let Some(style) = style {
            if !open_close_group {
                self.buffer.push(I::Event(E::Begin(G::Normal)));
            }
            self.buffer.push(I::Event(E::StateChange(SC::Style(style))));
        }

        self.buffer.push(I::Event(E::Visual(V::Fraction(bar_size))));
        let numerator = lex::argument(&mut self.content)?;
        self.handle_argument(numerator)?;
        let denominator = lex::argument(&mut self.content)?;
        self.handle_argument(denominator)?;
        if open_close_group || style.is_some() {
            self.buffer.push(I::Event(E::End));
        }

        Ok(())
    }

    fn new_command(&mut self, should_already_exist: Option<bool>) -> InnerResult<()> {
        let mut group = lex::brace_argument(&mut self.content)?;
        let cs = lex::control_sequence(&mut group)?;

        if should_already_exist.is_some_and(|sae| sae != self.macro_context.contains(cs)) {
            return Err(if should_already_exist.unwrap() {
                ErrorKind::MacroNotDefined
            } else {
                ErrorKind::MacroAlreadyDefined
            });
        }

        if !group.is_empty() {
            return Err(ErrorKind::Argument);
        }
        self.state.skip_scripts = true;
        let arg_count = lex::optional_argument(&mut self.content)?
            .unwrap_or("0")
            .parse::<u8>()
            .map_err(|_| ErrorKind::Number)?;
        let first_arg_default = lex::optional_argument(&mut self.content)?;
        if arg_count > 9 || (arg_count == 0 && first_arg_default.is_some()) {
            return Err(ErrorKind::TooManyParams);
        }

        let replacement_text = lex::brace_argument(&mut self.content)?;

        if self.macro_context.contains(cs) && should_already_exist.is_none() {
            return Ok(());
        }
        self.macro_context
            .insert_command(cs, arg_count, first_arg_default, replacement_text)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AtomClass {
    Ord,
    Op,
    Bin,
    Rel,
    Open,
    Close,
    Punct,
    Inner,
}
