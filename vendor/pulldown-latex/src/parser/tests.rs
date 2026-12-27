use super::*;

use crate::event::{
    Content, DelimiterType, Dimension, DimensionUnit, RelationContent, ScriptPosition, Visual,
};

#[test]
fn substr_instructions() {
    let store = Storage::new();
    let parser = Parser::new("\\bar{y}", &store);

    let events = parser.collect::<Result<Vec<_>, ParserError>>().unwrap();

    assert_eq!(
        events,
        vec![
            Event::Script {
                ty: ScriptType::Superscript,
                position: ScriptPosition::AboveBelow
            },
            Event::Begin(Grouping::Normal),
            Event::Content(Content::Ordinary {
                content: 'y',
                stretchy: false
            }),
            Event::End,
            Event::Content(Content::Ordinary {
                content: '‾',
                stretchy: false,
            }),
        ]
    );
}

#[test]
fn subsuperscript() {
    let store = Storage::new();
    let parser = Parser::new(r"a^{1+3}_2", &store);
    let events = parser.collect::<Result<Vec<_>, ParserError>>().unwrap();

    assert_eq!(
        events,
        vec![
            Event::Script {
                ty: ScriptType::SubSuperscript,
                position: ScriptPosition::Right
            },
            Event::Content(Content::Ordinary {
                content: 'a',
                stretchy: false,
            }),
            Event::Content(Content::Number("2")),
            Event::Begin(Grouping::Normal),
            Event::Content(Content::Number("1")),
            Event::Content(Content::BinaryOp {
                content: '+',
                small: false
            }),
            Event::Content(Content::Number("3")),
            Event::End,
        ]
    );
}
#[test]
fn subscript_torture() {
    let store = Storage::new();
    let parser = Parser::new(r"a_{5_{5_{5_{5_{5_{5_{5_{5_{5_{5_{5_5}}}}}}}}}}}", &store);
    let events = parser.collect::<Result<Vec<_>, ParserError>>().unwrap();

    assert_eq!(
        events,
        vec![
            Event::Script {
                ty: ScriptType::Subscript,
                position: ScriptPosition::Right
            },
            Event::Content(Content::Ordinary {
                content: 'a',
                stretchy: false,
            }),
            Event::Begin(Grouping::Normal),
            Event::Script {
                ty: ScriptType::Subscript,
                position: ScriptPosition::Right
            },
            Event::Content(Content::Number("5")),
            Event::Begin(Grouping::Normal),
            Event::Script {
                ty: ScriptType::Subscript,
                position: ScriptPosition::Right
            },
            Event::Content(Content::Number("5")),
            Event::Begin(Grouping::Normal),
            Event::Script {
                ty: ScriptType::Subscript,
                position: ScriptPosition::Right
            },
            Event::Content(Content::Number("5")),
            Event::Begin(Grouping::Normal),
            Event::Script {
                ty: ScriptType::Subscript,
                position: ScriptPosition::Right
            },
            Event::Content(Content::Number("5")),
            Event::Begin(Grouping::Normal),
            Event::Script {
                ty: ScriptType::Subscript,
                position: ScriptPosition::Right
            },
            Event::Content(Content::Number("5")),
            Event::Begin(Grouping::Normal),
            Event::Script {
                ty: ScriptType::Subscript,
                position: ScriptPosition::Right
            },
            Event::Content(Content::Number("5")),
            Event::Begin(Grouping::Normal),
            Event::Script {
                ty: ScriptType::Subscript,
                position: ScriptPosition::Right
            },
            Event::Content(Content::Number("5")),
            Event::Begin(Grouping::Normal),
            Event::Script {
                ty: ScriptType::Subscript,
                position: ScriptPosition::Right
            },
            Event::Content(Content::Number("5")),
            Event::Begin(Grouping::Normal),
            Event::Script {
                ty: ScriptType::Subscript,
                position: ScriptPosition::Right
            },
            Event::Content(Content::Number("5")),
            Event::Begin(Grouping::Normal),
            Event::Script {
                ty: ScriptType::Subscript,
                position: ScriptPosition::Right
            },
            Event::Content(Content::Number("5")),
            Event::Begin(Grouping::Normal),
            Event::Script {
                ty: ScriptType::Subscript,
                position: ScriptPosition::Right
            },
            Event::Content(Content::Number("5")),
            Event::Content(Content::Number("5")),
            Event::End,
            Event::End,
            Event::End,
            Event::End,
            Event::End,
            Event::End,
            Event::End,
            Event::End,
            Event::End,
            Event::End,
            Event::End,
        ]
    )
}

#[test]
fn fraction() {
    let store = Storage::new();
    let parser = Parser::new(r"\frac{1}{2}_2^4", &store);
    let events = parser.collect::<Result<Vec<_>, ParserError>>().unwrap();

    assert_eq!(
        events,
        vec![
            Event::Script {
                ty: ScriptType::SubSuperscript,
                position: ScriptPosition::Right
            },
            Event::Visual(Visual::Fraction(None)),
            Event::Begin(Grouping::Normal),
            Event::Content(Content::Number("1")),
            Event::End,
            Event::Begin(Grouping::Normal),
            Event::Content(Content::Number("2")),
            Event::End,
            Event::Content(Content::Number("2")),
            Event::Content(Content::Number("4")),
        ]
    );
}

#[test]
fn multidigit_number() {
    let store = Storage::new();
    let parser = Parser::new("123", &store);
    let events = parser.collect::<Result<Vec<_>, ParserError>>().unwrap();

    assert_eq!(events, vec![Event::Content(Content::Number("123"))]);
}

#[test]
fn non_greedy_number_argument() {
    let store = Storage::new();
    let parser = Parser::new(r"\frac12", &store);
    let events = parser.collect::<Result<Vec<_>, ParserError>>().unwrap();

    assert_eq!(
        events,
        vec![
            Event::Visual(Visual::Fraction(None)),
            Event::Content(Content::Number("1")),
            Event::Content(Content::Number("2")),
        ]
    );
}

#[test]
fn non_greedy_number_argument_sqrt() {
    let store = Storage::new();
    let parser = Parser::new(r"\sqrt12", &store);
    let events = parser.collect::<Result<Vec<_>, ParserError>>().unwrap();

    assert_eq!(
        events,
        vec![
            Event::Visual(Visual::SquareRoot),
            Event::Content(Content::Number("1")),
            Event::Content(Content::Number("2")),
        ]
    );
}

#[test]
fn non_greedy_decimal_argument() {
    let store = Storage::new();
    let parser = Parser::new(r"\frac1.5{x}", &store);
    let events = parser.collect::<Result<Vec<_>, ParserError>>().unwrap();

    assert_eq!(
        events,
        vec![
            Event::Visual(Visual::Fraction(None)),
            Event::Content(Content::Number("1")),
            Event::Content(Content::Punctuation('.')),
            Event::Content(Content::Number("5")),
            Event::Begin(Grouping::Normal),
            Event::Content(Content::Ordinary {
                content: 'x',
                stretchy: false
            }),
            Event::End,
        ]
    );
}

#[test]
fn error() {
    let store = Storage::new();
    let parser = Parser::new(
        r"\def\blah#1#2{\fra#1#2} \def\abc#1{\blah{a}#1} \abc{b}",
        &store,
    );
    let events = parser.collect::<Vec<_>>();

    assert!(events[0].is_err());
}

#[test]
fn no_limits() {
    let store = Storage::new();
    let parser = Parser::new(r#"\lim \nolimits _{x \to 0} f(x)"#, &store);
    let events = parser.collect::<Result<Vec<_>, ParserError>>().unwrap();
    assert_eq!(
        events,
        vec![
            Event::Script {
                ty: ScriptType::Subscript,
                position: ScriptPosition::Right
            },
            Event::Content(Content::Function("lim")),
            Event::Begin(Grouping::Normal),
            Event::Content(Content::Ordinary {
                content: 'x',
                stretchy: false
            }),
            Event::Content(Content::Relation {
                content: RelationContent::single_char('→'),
                small: false
            }),
            Event::Content(Content::Number("0")),
            Event::End,
            Event::Content(Content::Ordinary {
                content: 'f',
                stretchy: false
            }),
            Event::Content(Content::Delimiter {
                content: '(',
                size: None,
                ty: DelimiterType::Open
            }),
            Event::Content(Content::Ordinary {
                content: 'x',
                stretchy: false
            }),
            Event::Content(Content::Delimiter {
                content: ')',
                size: None,
                ty: DelimiterType::Close
            }),
        ]
    );
}

#[test]
fn struts() {
    let store = Storage::new();

    for (input, height) in [(r"\mathstrut", 0.7), (r"\strut", 1.0)] {
        let events = Parser::new(input, &store)
            .collect::<Result<Vec<_>, ParserError>>()
            .unwrap();

        assert_eq!(
            events,
            vec![Event::Space {
                width: None,
                height: Some(Dimension::new(height, DimensionUnit::Em)),
                depth: None,
            }]
        );
    }
}

#[test]
fn expansions_in_groups() {
    let store = Storage::new();
    let mut parser = Parser::new(
        r"\def\abc#1{#1} {\abc{a} + \abc{b}} = c \shoulderror",
        &store,
    );
    assert!(parser.by_ref().collect::<Result<Vec<_>, _>>().is_err());
    assert!(parser.span_stack.expansions.is_empty());
}
