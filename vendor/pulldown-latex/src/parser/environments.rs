use super::{lex, AlignmentCount, Argument, ErrorKind, InnerParser, InnerResult, Instruction as I};
use crate::event::{
    ArrayColumn as AC, ColumnAlignment, EnvironmentFlow, Event as E, Grouping as G, GroupingKind,
    Line, MatrixType, Style as S,
};
impl InnerParser<'_, '_> {
    pub(super) fn begin_environment(&mut self) -> InnerResult<()> {
        let Argument::Group(argument) = lex::argument(&mut self.content)? else {
            return Err(ErrorKind::Argument);
        };

        let mut style = None;
        let mut wrap: Option<(char, char)> = None;

        let (environment, align_count, grouping_kind) = match argument {
            "array" => {
                let (grouping, count) = self.array_environment()?;
                (grouping, count, GroupingKind::Array { display: false })
            }
            "darray" => {
                style = Some(S::Display);
                let (grouping, count) = self.array_environment()?;
                (grouping, count, GroupingKind::Array { display: true })
            }
            "matrix" => (
                G::Matrix {
                    alignment: ColumnAlignment::Center,
                },
                u16::MAX,
                GroupingKind::Matrix {
                    ty: MatrixType::Normal,
                    column_spec: false,
                },
            ),
            "matrix*" => (
                G::Matrix {
                    alignment: self
                        .optional_alignment()?
                        .unwrap_or(ColumnAlignment::Center),
                },
                u16::MAX,
                GroupingKind::Matrix {
                    ty: MatrixType::Normal,
                    column_spec: true,
                },
            ),
            "smallmatrix" => {
                style = Some(S::Script);
                (
                    G::Matrix {
                        alignment: ColumnAlignment::Center,
                    },
                    u16::MAX,
                    GroupingKind::Matrix {
                        ty: MatrixType::Small,
                        column_spec: false,
                    },
                )
            }
            "pmatrix" => {
                wrap = Some(('(', ')'));
                (
                    G::Matrix {
                        alignment: ColumnAlignment::Center,
                    },
                    u16::MAX,
                    GroupingKind::Matrix {
                        ty: MatrixType::Parens,
                        column_spec: false,
                    },
                )
            }
            "pmatrix*" => {
                wrap = Some(('(', ')'));
                (
                    G::Matrix {
                        alignment: self
                            .optional_alignment()?
                            .unwrap_or(ColumnAlignment::Center),
                    },
                    u16::MAX,
                    GroupingKind::Matrix {
                        ty: MatrixType::Parens,
                        column_spec: true,
                    },
                )
            }
            "bmatrix" => {
                wrap = Some(('[', ']'));
                (
                    G::Matrix {
                        alignment: ColumnAlignment::Center,
                    },
                    u16::MAX,
                    GroupingKind::Matrix {
                        ty: MatrixType::Brackets,
                        column_spec: false,
                    },
                )
            }
            "bmatrix*" => {
                wrap = Some(('[', ']'));
                (
                    G::Matrix {
                        alignment: self
                            .optional_alignment()?
                            .unwrap_or(ColumnAlignment::Center),
                    },
                    u16::MAX,
                    GroupingKind::Matrix {
                        ty: MatrixType::Brackets,
                        column_spec: true,
                    },
                )
            }
            "vmatrix" => {
                wrap = Some(('|', '|'));
                (
                    G::Matrix {
                        alignment: ColumnAlignment::Center,
                    },
                    u16::MAX,
                    GroupingKind::Matrix {
                        ty: MatrixType::Vertical,
                        column_spec: false,
                    },
                )
            }
            "vmatrix*" => {
                wrap = Some(('|', '|'));
                (
                    G::Matrix {
                        alignment: self
                            .optional_alignment()?
                            .unwrap_or(ColumnAlignment::Center),
                    },
                    u16::MAX,
                    GroupingKind::Matrix {
                        ty: MatrixType::Vertical,
                        column_spec: true,
                    },
                )
            }
            "Vmatrix" => {
                wrap = Some(('‖', '‖'));
                (
                    G::Matrix {
                        alignment: ColumnAlignment::Center,
                    },
                    u16::MAX,
                    GroupingKind::Matrix {
                        ty: MatrixType::DoubleVertical,
                        column_spec: false,
                    },
                )
            }
            "Vmatrix*" => {
                wrap = Some(('‖', '‖'));
                (
                    G::Matrix {
                        alignment: self
                            .optional_alignment()?
                            .unwrap_or(ColumnAlignment::Center),
                    },
                    u16::MAX,
                    GroupingKind::Matrix {
                        ty: MatrixType::DoubleVertical,
                        column_spec: true,
                    },
                )
            }
            "Bmatrix" => {
                wrap = Some(('{', '}'));
                (
                    G::Matrix {
                        alignment: ColumnAlignment::Center,
                    },
                    u16::MAX,
                    GroupingKind::Matrix {
                        ty: MatrixType::Braces,
                        column_spec: false,
                    },
                )
            }
            "Bmatrix*" => {
                wrap = Some(('{', '}'));
                (
                    G::Matrix {
                        alignment: self
                            .optional_alignment()?
                            .unwrap_or(ColumnAlignment::Center),
                    },
                    u16::MAX,
                    GroupingKind::Matrix {
                        ty: MatrixType::Braces,
                        column_spec: true,
                    },
                )
            }
            "cases" => (
                G::Cases { left: true },
                1,
                GroupingKind::Cases {
                    left: true,
                    display: false,
                },
            ),
            "dcases" => {
                style = Some(S::Display);
                (
                    G::Cases { left: true },
                    1,
                    GroupingKind::Cases {
                        left: true,
                        display: true,
                    },
                )
            }
            "rcases" => (
                G::Cases { left: false },
                1,
                GroupingKind::Cases {
                    left: false,
                    display: false,
                },
            ),
            "drcases" => {
                style = Some(S::Display);
                (
                    G::Cases { left: false },
                    1,
                    GroupingKind::Cases {
                        left: false,
                        display: true,
                    },
                )
            }
            "equation" => (
                G::Equation { eq_numbers: true },
                0,
                GroupingKind::Equation { eq_numbers: true },
            ),
            "equation*" => (
                G::Equation { eq_numbers: false },
                0,
                GroupingKind::Equation { eq_numbers: false },
            ),
            "align" => (
                G::Align { eq_numbers: true },
                u16::MAX,
                GroupingKind::Align { eq_numbers: true },
            ),
            "align*" => (
                G::Align { eq_numbers: false },
                u16::MAX,
                GroupingKind::Align { eq_numbers: false },
            ),
            "aligned" => (G::Aligned, u16::MAX, GroupingKind::Aligned),
            "gather" => (
                G::Gather { eq_numbers: true },
                0,
                GroupingKind::Gather { eq_numbers: true },
            ),
            "gather*" => (
                G::Gather { eq_numbers: false },
                0,
                GroupingKind::Gather { eq_numbers: false },
            ),
            "gathered" => (G::Gathered, 0, GroupingKind::Gathered),
            "alignat" => {
                let pairs = self.alignment_pairs()?;
                (
                    G::Alignat {
                        pairs,
                        eq_numbers: true,
                    },
                    pairs * 2 - 1,
                    GroupingKind::Alignat { eq_numbers: true },
                )
            }
            "alignat*" => {
                let pairs = self.alignment_pairs()?;
                (
                    G::Alignat {
                        pairs,
                        eq_numbers: false,
                    },
                    pairs * 2 - 1,
                    GroupingKind::Alignat { eq_numbers: false },
                )
            }
            "alignedat" => {
                let pairs = self.alignment_pairs()?;
                (
                    G::Alignedat { pairs },
                    pairs * 2 - 1,
                    GroupingKind::Alignedat,
                )
            }
            "subarray" => {
                let alignment = match lex::argument(&mut self.content)? {
                    Argument::Group("l") => ColumnAlignment::Left,
                    Argument::Group("c") => ColumnAlignment::Center,
                    Argument::Group("r") => ColumnAlignment::Right,
                    _ => return Err(ErrorKind::Argument),
                };
                (G::SubArray { alignment }, 0, GroupingKind::SubArray)
            }
            "multline" => (G::Multline, 0, GroupingKind::Multline),
            "split" => (G::Split, 1, GroupingKind::Split),
            _ => return Err(ErrorKind::Environment),
        };

        let wrap_used = if let Some((left, right)) = wrap {
            self.buffer
                .push(I::Event(E::Begin(G::LeftRight(Some(left), Some(right)))));
            true
        } else {
            false
        };

        let horizontal_lines = lex::horizontal_lines(&mut self.content);
        let content = lex::group_content(&mut self.content, grouping_kind)?;
        self.buffer.push(I::Event(E::Begin(environment)));
        if style.is_some() || !horizontal_lines.is_empty() {
            self.buffer
                .push(I::Event(E::EnvironmentFlow(EnvironmentFlow::TableStart {
                    lines: horizontal_lines,
                    style,
                })));
        }
        self.buffer.extend([
            I::SubGroup {
                content,
                allowed_alignment_count: Some(AlignmentCount::new(align_count)),
            },
            I::Event(E::End),
        ]);

        if wrap_used {
            self.buffer.push(I::Event(E::End));
        }
        Ok(())
    }
    fn alignment_pairs(&mut self) -> InnerResult<u16> {
        let mut arg = lex::brace_argument(&mut self.content)?;
        let pairs = lex::unsigned_integer(&mut arg)?;
        if !arg.trim().is_empty() || !(1..=usize::from(u16::MAX / 2)).contains(&pairs) {
            return Err(ErrorKind::Argument);
        }
        Ok(pairs as u16)
    }
    fn array_environment(&mut self) -> InnerResult<(G, u16)> {
        let Argument::Group(array_columns_str) = lex::argument(&mut self.content)? else {
            return Err(ErrorKind::Argument);
        };

        let columns = array_columns_str
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .map(|c| {
                Ok(match c {
                    'c' => AC::Column(ColumnAlignment::Center),
                    'l' => AC::Column(ColumnAlignment::Left),
                    'r' => AC::Column(ColumnAlignment::Right),
                    '|' => AC::Separator(Line::Solid),
                    ':' => AC::Separator(Line::Dashed),
                    _ => return Err(ErrorKind::Argument),
                })
            })
            .collect::<InnerResult<Box<[_]>>>()?;
        let count = columns
            .iter()
            .filter(|col| matches!(col, AC::Column(_)))
            .count();
        let limit = u16::try_from(count)
            .map_err(|_| ErrorKind::Argument)?
            .checked_sub(1)
            .ok_or(ErrorKind::ArrayNoColumns)?;
        Ok((G::Array(columns), limit))
    }

    fn optional_alignment(&mut self) -> InnerResult<Option<ColumnAlignment>> {
        let alignment = lex::optional_argument(&mut self.content)?;
        Ok(match alignment {
            Some("c") => Some(ColumnAlignment::Center),
            Some("l") => Some(ColumnAlignment::Left),
            Some("r") => Some(ColumnAlignment::Right),
            None => None,
            _ => return Err(ErrorKind::Argument),
        })
    }
}
