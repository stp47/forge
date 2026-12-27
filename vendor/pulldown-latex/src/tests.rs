use crate::{
    compat::Compatibility,
    config::DisplayMode,
    event::{Content, EnvironmentFlow, Grouping, StateChange, Style, Visual},
    mathml::{push_mathml, write_mathml_strict},
    Event, Parser, RenderConfig, Storage,
};
use std::io;

fn render(tex: &str, config: RenderConfig<'_>) -> io::Result<String> {
    let store = Storage::new();
    let mut out = Vec::new();
    write_mathml_strict(&mut out, Parser::new(tex, &store), config)?;
    Ok(String::from_utf8(out).unwrap())
}
fn native(tex: &str) -> String {
    render(tex, RenderConfig::default()).unwrap()
}
fn web(tex: &str) -> String {
    render(
        tex,
        RenderConfig {
            compatibility: Compatibility::WEB,
            ..RenderConfig::default()
        },
    )
    .unwrap()
}

#[test]
fn equivalent_groups_and_directional_arrows() {
    assert_eq!(native(r"{a+b}"), native(r"\begingroup a+b\endgroup"));
    for (command, arrow) in [("xleftarrow", '←'), ("xrightarrow", '→')] {
        for (lower, tag) in [("", "<mover"), ("[i]", "<munderover")] {
            let out = native(&format!(r"\{command}{lower}{{x}}"));
            assert!(out.contains(arrow) && out.contains(tag), "{out}");
        }
    }
}

#[test]
fn append_preserves_existing_text_and_unicode() {
    let store = Storage::new();
    let mut out = String::from("π ");
    for expr in [r"\alpha", r"\overline{β}"] {
        crate::push_mathml(&mut out, Parser::new(expr, &store), RenderConfig::default()).unwrap();
    }
    assert_eq!(
        out,
        format!("π {}{}", native(r"\alpha"), native(r"\overline{β}"))
    );
}

#[test]
fn writer_handles_short_writes_and_propagates_output_limits() {
    struct Sink {
        bytes: Vec<u8>,
        limit: usize,
    }

    impl io::Write for Sink {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let len = data.len().min(3).min(self.limit - self.bytes.len());
            self.bytes.extend_from_slice(&data[..len]);
            Ok(len)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let tex = r"\textcolor{red}{\boxed{\frac{\alpha_i}{\sqrt[3]{x}}}}+\cancel{y}";
    for compatibility in [Compatibility::default(), Compatibility::WEB] {
        let config = RenderConfig {
            compatibility,
            ..Default::default()
        };
        let expected = render(tex, config).unwrap();
        assert!(expected.contains("color: rgb(255 0 0)"));
        for limit in [0, 1, expected.len() / 2, expected.len() - 1, expected.len()] {
            let mut out = Sink {
                bytes: Vec::new(),
                limit,
            };
            let storage = Storage::new();
            let result = write_mathml_strict(&mut out, Parser::new(tex, &storage), config);
            assert_eq!(out.bytes, expected.as_bytes()[..limit]);
            if limit < expected.len() {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WriteZero);
            } else {
                result.unwrap();
            }
        }
    }
}

#[test]
fn comments_behave_like_ignored_input_at_token_boundaries() {
    for (with_comments, plain) in [
        ("x% comment\n_i^2", "x_i^2"),
        ("\\frac% numerator\n{x}% denominator\n{y}", r"\frac{x}{y}"),
        ("\\left( x \\right .", r"\left(x\right."),
        ("\\sqrt% index\n[3]{x}", r"\sqrt[3]{x}"),
        (
            "\\sum% placement\n\\limits% index\n_{i} x",
            r"\sum\limits_{i} x",
        ),
        ("{α% }ignored\n+β}", "{α+β}"),
        ("x\u{2003}^2", "x^2"),
    ] {
        assert_eq!(native(with_comments), native(plain));
    }
    assert!(native(r"{x\%y}").contains('%'));
    assert!(native(r"{x\}y}").contains('}'));
}

#[test]
fn limits_follow_local_math_style_and_restore_the_parent() {
    let block = RenderConfig {
        display_mode: DisplayMode::Block,
        ..Default::default()
    };
    for expr in [
        r"\frac{\sum_i x}{y}",
        r"\tfrac{\sum_i x}{y}",
        r"x^{\sum_i x}",
        r"\sqrt[\sum_i x]{y}",
        r"{\textstyle{\sum_i x}}",
        r"\sqrt\sum_i",
    ] {
        let out = render(&format!("{expr}+\\sum_j"), block).unwrap();
        assert_eq!(out.matches("<msub>").count(), 1, "{out}");
        assert_eq!(out.matches("<munder>").count(), 1, "{out}");
    }
    for expr in [
        r"{\displaystyle{\sum_i}}",
        r"x^{\displaystyle\sum_i}",
        r"\boxed{\sum_i}",
    ] {
        assert!(native(expr).contains("<munder>"), "{expr}");
    }
    assert!(native(r"\int\limits_0^1").contains("<munderover>"));
    assert!(render(r"\int\displaylimits_0^1", block)
        .unwrap()
        .contains("<munderover>"));
    assert!(render(r"\sum\nolimits_0^1", block)
        .unwrap()
        .contains("<msubsup>"));
    assert!(render(r"\sum\limitsfoo", block).is_err());
}

#[test]
fn table_style_covers_every_cell_and_stays_local() {
    for (expr, style) in [
        (
            r"\begin{darray}{cc}\sum_i&\sum_i\\\sum_i&\sum_i\end{darray}",
            true,
        ),
        (
            r"\begin{aligned}\sum_i&\sum_i\\\sum_i&\sum_i\end{aligned}",
            true,
        ),
        (
            r"\begin{matrix}\sum_i&\sum_i\\\sum_i&\sum_i\end{matrix}",
            false,
        ),
    ] {
        let out = native(expr);
        assert_eq!(
            out.matches(if style { "<munder>" } else { "<msub>" })
                .count(),
            4,
            "{out}"
        );
    }
    assert!(native(r"\begin{smallmatrix}a&b\end{smallmatrix}").contains("scriptlevel=\"1\""));
    assert_eq!(
        native(r"\mathbf{\begin{matrix}a&b\end{matrix}}c")
            .matches("𝐚")
            .count(),
        1
    );
}

#[test]
fn primes_share_one_superscript_and_preserve_order() {
    assert_eq!(native("f'(x)"), native(r"f^\prime(x)"));
    assert_eq!(native("x''_n"), native(r"x_n^{\prime\prime}"));
    assert_eq!(native("x_n''"), native("x''_n"));
    assert_eq!(native("f'^2"), native(r"f^{\prime 2}"));
    assert!(render("a^2'", RenderConfig::default()).is_err());
}

#[test]
fn tuple_punctuation_and_function_boundaries() {
    let tuple = native("(1,2.5,3)");
    assert_eq!(tuple.matches("<mo>,</mo>").count(), 2);
    assert!(tuple.contains("<mn>2.5</mn>"));
    for expr in [r"\sin+\cos", r"\lim_{x}=y", r"\sin,\cos", r"(\sin)"] {
        assert!(!native(expr).contains('\u{2061}'), "{expr}");
    }
    assert!(native(r"\sin(x)").contains('\u{2061}'));
    assert!(native(r"a\pmod{n}^2").contains("</mo></mrow><mn>2</mn></msup>"));
}

#[test]
fn compatibility_targets_specific_marks_and_sizes() {
    for (expr, class) in [
        (r"\widecheck{abc}", "math-check"),
        (r"\widetilde{abc}", "math-tilde"),
    ] {
        assert!(!native(expr).contains("class="));
        assert!(web(expr).contains(class));
        assert!(web(expr).contains("<mover>"));
    }
    assert!(!native(r"\Big(").contains("<mspace"));
    assert!(web(r"\Big(").contains("<mspace/></mrow>"));
    assert_eq!(
        native(r"\left(a\middle|b\right)"),
        web(r"\left(a\middle|b\right)")
    );
    assert!(!web(r"\left(a\middle|b\right)").contains("minsize"));
}

#[test]
fn ordinary_formulas_do_not_depend_on_compatibility() {
    for src in [
        r"x^2+y_1",
        r"\frac{\sin x}{\sqrt{y}}",
        r"\sum_{i=0}^n i",
        r"\not=",
        r"\left(a+b\right)",
    ] {
        assert_eq!(native(src), web(src));
    }
}

#[test]
fn delimiters_respect_control_words_and_braced_optional_content() {
    assert_eq!(
        native(r"\begingroup x+\begingroup y\endgroup\endgroup"),
        native("{x+{y}}")
    );
    for expr in [
        r"\left(\leftarrow\right)",
        r"\left(\rightarrow\right)",
        r"\sqrt[{]}]{x}",
    ] {
        assert_eq!(native(expr), web(expr));
    }
}

#[test]
fn arrow_accents_are_unspaced_operators() {
    for expr in [r"\overrightarrow{abc}", r"\underleftarrow{abc}"] {
        assert!(native(expr).contains("stretchy=\"true\" lspace=\"0\" rspace=\"0\""));
    }
}

#[test]
fn wide_marks_are_scoped_to_their_own_operands() {
    let expr = r"\overline{ab}^2";
    assert!(native(expr).contains("</mo></mover><mn>2</mn>"));
    assert!(web(expr).contains("<msup><mrow class=\"math-overline\">"));
    for expr in [r"\overbracket{x}", r"\undergroup{x}"] {
        assert!(!native(expr).contains("class="));
        assert!(web(expr).contains("math-bracket"));
    }
    for expr in [r"\widehat{ab}", r"\underline{ab}", r"\overrightarrow{x}"] {
        assert_eq!(native(expr), web(expr));
    }
}

#[test]
fn negative_spacing_has_only_one_source_of_displacement() {
    for expr in [r"a\!b", r"a\negmedspace b", r"a\negthickspace b"] {
        let raw = native(expr);
        assert!(raw.contains("width=\"-") && !raw.contains("margin"));
        assert!(web(expr).contains("width=\"0em\" style=\"margin-left: -"));
    }
    assert_eq!(web(r"a\,b"), native(r"a\,b"));
}

#[test]
fn enclosures_are_independent_and_never_duplicated() {
    let source = r"\boxed{\cancel{x}}";
    let raw = native(source);
    assert_eq!(raw.matches("<menclose ").count(), 2);
    assert!(!raw.contains("class="));
    let out = web(source);
    assert!(!out.contains("menclose"));
    assert_eq!(out.matches("math-box").count(), 1);
    assert_eq!(out.matches("math-strike").count(), 1);
    let selected = render(
        source,
        RenderConfig {
            compatibility: Compatibility {
                boxes: true,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .unwrap();
    assert!(selected.contains("math-box") && selected.contains("updiagonalstrike"));
    assert!(!selected.contains("math-strike"));
}

#[test]
fn tables_keep_structural_markup_with_or_without_styles() {
    for input in [
        r"\begin{array}{||l:r|}\hline a&b\\\hdashline c&d\end{array}",
        r"\begin{darray}{l|r}\hline a&b\\c&d\end{darray}",
    ] {
        let plain = native(input);
        assert!(plain.contains("<mtable") && !plain.contains("class="));
        assert_eq!(plain.matches("<mtd>").count(), 4);
        let styled = web(input);
        assert!(
            styled.contains("menv-hline")
                && styled.contains("cell-left")
                && styled.contains("cell-right")
        );
    }
}

#[test]
fn function_spacing_never_adds_operands() {
    let scripted = native(r"x\sin^2 y");
    assert!(scripted.contains("/><msup><mi>sin</mi><mn>2</mn></msup><mo>\u{2061}</mo>"));
    assert!(native(r"x\overset1\lim").contains("/><mover><mi>lim</mi><mn>1</mn></mover>"));
    for expr in [r"\frac\sin\cos", r"x^\sin y", r"\sqrt\lim x"] {
        let out = native(expr);
        assert!(
            !out.contains("mspace") && !out.contains('\u{2061}'),
            "{out}"
        );
    }
}

#[test]
fn script_arguments_are_grouped_and_ordered() {
    assert_eq!(native("x^{uv} _{12}"), native("x_{12}^{uv}"));
    assert_eq!(native("x^a_b"), native("x_b^a"));
    assert!(native(r"\sqrt[n+1]{x}")
        .contains("</mrow><mrow><mi>n</mi><mo>+</mo><mn>1</mn></mrow></mroot>"));
    assert!(native(r"\overset{a}{b}")
        .contains("<mover><mrow><mi>b</mi></mrow><mrow><mi>a</mi></mrow></mover>"));
}

#[test]
fn sideset_preserves_both_pairs_and_empty_slots() {
    let src = r"\sideset{^b_a}{_c^d}\sum";
    let out = native(src);
    assert!(out.contains("<mmultiscripts>"));
    assert!(out.contains("<mrow><mi>c</mi></mrow><mrow><mi>d</mi></mrow><mprescripts/><mrow><mi>a</mi></mrow><mrow><mi>b</mi></mrow>"));
    assert_eq!(
        native(r"\sideset{}{^x}\prod")
            .matches("<mrow></mrow>")
            .count(),
        3
    );
    for input in [
        r"\sideset{a}{}\sum",
        r"\sideset{^a^b}{}\sum",
        r"\sideset{}{_}\sum",
    ] {
        assert!(render(input, RenderConfig::default()).is_err());
    }
}

#[test]
fn grouped_and_simple_negations_preserve_single_symbols() {
    for symbol in ["=", r"\in", r"\subseteq"] {
        assert_eq!(
            native(&format!(r"\not{{{symbol}}}")),
            native(&format!(r"\not{symbol}"))
        );
    }
    assert!(native(r"\not{x+y}").contains("updiagonalstrike"));
    assert!(web(r"\not{x+y}").contains("math-strike"));
}

#[test]
fn strings_and_dimensions_are_valid_in_xml() {
    let out = render(
        r"\strut\mathstrut\mkern9mu\text{ }\text{<&>}",
        RenderConfig {
            annotation: Some("<&>"),
            xml: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(out.matches("<mspace").count(), 3);
    assert!(out.contains("width=\"0.5em\""));
    assert_eq!(out.matches("&#160;").count(), 1);
    assert_eq!(out.matches("&lt;&amp;&gt;").count(), 2);
    assert!(native(r"\text x+y").contains("<mtext>x</mtext>"));
    assert!(native(r"\operatorname x+y").contains(">x</mi>"));
}

#[test]
fn greek_letters_and_mathematical_alphabets_preserve_identity() {
    for (input, text) in [
        (r"\mu", "μ"),
        (r"\Game", "⅁"),
        (r"\ast", "∗"),
        (r"\barwedge", "⊼"),
        (r"\varnothing", "∅"),
        (r"\mathfrak{I}", "ℑ"),
        (r"\mathbf{\mu}", "𝛍"),
        (r"\mathbf{Ϝ}", "𝟊"),
    ] {
        assert!(native(input).contains(text), "{input}");
    }
    let out = native(r"\mathsfit{ABCDEFGHIJKLMNOPQRSTUVWXYZ}");
    for code in 0x1d608..=0x1d621 {
        assert!(out.contains(char::from_u32(code).unwrap()));
    }
}

#[test]
fn display_math_has_one_row_even_with_annotation() {
    for annotation in [None, Some("x+y")] {
        let out = render(
            "x+y",
            RenderConfig {
                display_mode: DisplayMode::Block,
                annotation,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(out.matches("<mrow>").count(), 1);
        assert_eq!(out.matches("</mrow>").count(), 1);
    }
}

#[test]
fn macro_defaults_and_delimiters() {
    let sequential = format!(r"\def\x{{a}}{}", r"\x".repeat(128));
    assert_eq!(native(&sequential), native(&"a".repeat(128)));
    assert_eq!(native(r"\newcommand{\foo}{a}\foo"), native("a"));
    assert_eq!(
        native(r"\providecommand{\foo}{a}\renewcommand{\foo}{b}\foo"),
        native("b")
    );
    assert_eq!(
        native(r"\genfrac{(}{)}{0pt}{0}{n}{k}"),
        native(r"\genfrac(){0pt}{0}{n}{k}")
    );
    assert!(native(r"\genfrac{\langle}{\rangle}{}{}{a}{b}").contains("<mfrac>"));
}

#[test]
fn text_escapes_are_decoded_before_xml_encoding() {
    let out = native(r"\text{cost \$5 \& 10\% \#1\_\{x\}}");
    assert!(
        out.contains("<mtext>cost $5 &amp; 10% #1_{x}</mtext>"),
        "{out}"
    );
    assert_eq!(native("\\text{a% skip\n  b}"), native(r"\text{ab}"));
    assert!(native(r"\text{a~b}").contains("a\u{a0}b"));
    assert_eq!(native(r"\textrm{a\&b}"), native(r"\textrm{a&b}"));
    assert_eq!(native(r"\text\%"), native(r"\text{\%}"));
}

#[test]
fn macro_bindings_follow_groups_operands_and_cells() {
    for (input, direct) in [
        (r"\def\a{x}{\def\a{y}\a}\a", "{y}x"),
        (r"\def\a{x}{\def\a{y}{\def\a{z}\a}\a}\a", "{{z}y}x"),
        (r"\def\a{z}\frac{\def\a{y}\a}{\a}", r"\frac{y}{z}"),
        (r"\def\a{z}x_{\def\a{y}\a}^{\a}\a", "x_{y}^{z}z"),
        (
            r"\newcommand{\a}{x}\begingroup\renewcommand{\a}{y}\a\endgroup\a",
            "{y}x",
        ),
        (
            r"\def\a{z}\begin{matrix}\def\a{x}\a&\a\\\def\a{y}\a\\\a\end{matrix}\a",
            r"\begin{matrix}x&z\\y\\z\end{matrix}z",
        ),
        (r"\def\a{x}{\let\a=\alpha\a}\a", r"{\alpha}x"),
        (r"\def\a{x}\let\b=\a\def\a{y}\b\a", "xy"),
        (r"\def\a#1{#1^2}\let\b=\a\def\a{y}\b{x}\a", "x^2y"),
        (r"\let\a=\alpha\def\alpha{b}\a\alpha", r"\alpha b"),
        (r"\def\a{x}\let\a=\a\a", "x"),
        (r"{\def\a{x}\a}\newcommand{\a}{y}\a", "{x}y"),
    ] {
        assert_eq!(native(input), native(direct), "{input}");
    }
    for input in [
        r"{\def\local{x}}\local",
        r"\frac{\def\local{x}}{\local}",
        r"\begin{matrix}\def\local{x}\local&\local\end{matrix}",
    ] {
        assert!(render(input, RenderConfig::default()).is_err(), "{input}");
    }
}

#[test]
fn macro_expansion_preserves_token_boundaries() {
    for (input, direct) in [
        (r"\def\f{\alpha}\f x", r"\alpha x"),
        (r"\let\f=\alpha\f x", r"\alpha x"),
        (r"\def\f#1{#1x}\f\alpha", r"\alpha x"),
        (r"\def\f#1{\alpha#1}\f{x}", r"\alpha x"),
        (r"\newcommand{\f}[1]{\alpha#1}\f x", r"\alpha x"),
        (r"\def\A{x}\frac\A\A", r"\frac{x}{x}"),
        (r"\def\A{x}\sqrt\A", r"\sqrt{x}"),
        (
            r"\newcommand{\f}[1]{\text{#1}}\f{example}",
            r"\text{example}",
        ),
        (r"\def\f#1{\# #1}\f{n}", r"\# n"),
        (r"\def\f#1{#1^2}\f{a+b}", "a+b^2"),
        (r"\def\f#1{\frac{#1}{2}}\f{a+b}", r"\frac{a+b}{2}"),
        (r"\def\f#1!#{#1}\f x!{y}", "x{y}"),
        (r"\def\f#1,{#1^2}\f{a+b},", "a+b^2"),
        (r"\def\f#1,{#1^2}\f{a}+{b},", "{a}+{b}^2"),
        (r"\def\f#1,{\text{#1}}\f{a,b},", r"\text{a,b}"),
        (r"\def\f#1a{#1}\f\alpha a", r"\alpha"),
        (
            r"\buildrel\overline{a}\over{=}",
            r"\overset{\overline{a}}{=}",
        ),
        ("\\def\\f#1{#1% unused #9\n}\\f x", "x"),
        (r"\newcommand{\f}[9]{#9#1}\f123456789", "91"),
    ] {
        assert_eq!(native(input), native(direct), "{input}");
    }
}

#[test]
fn incomplete_optional_arguments_are_not_literal_brackets() {
    for input in [
        r"\sqrt[3",
        r"\sqrt[{a]b}{x}",
        r"\xrightarrow[below{above}",
        r"\begin{matrix}a\\[1pt b\end{matrix}",
        r"\begin{matrix}a\\[1pt junk]b\end{matrix}",
        r"\newcommand{\f}[1][y]{#1}\f[x",
    ] {
        assert!(render(input, RenderConfig::default()).is_err(), "{input}");
    }
    assert!(native(r"\sqrt[{a]b}]{x}").contains("<mroot>"));
    assert!(native(r"\sqrt{[}").contains("<msqrt>"));
    assert!(native(r"\begin{matrix}a\\[1pt]b\end{matrix}").contains("<mtable"));
}

#[test]
fn dimensions_require_a_number_and_a_complete_unit() {
    for input in [
        r"\hspace{em}",
        r"\hspace{.em}",
        r"\hspace{2em junk}",
        r"\Space{1em xyz}{1em}{1em}",
    ] {
        assert!(render(input, RenderConfig::default()).is_err(), "{input}");
    }
    assert_eq!(native(r"\hspace{.5em }"), native(r"\hspace{0.5em}"));
}

#[test]
fn argument_and_macro_depth_have_inclusive_limits() {
    let roots = r"\sqrt ".repeat(64);
    let mut aliases = String::new();
    for i in 0..65 {
        let name = "a".repeat(i + 1);
        aliases.push_str(&format!(r"\def\{name}{{"));
        if i == 0 {
            aliases.push('x');
        } else {
            aliases.push('\\');
            aliases.push_str(&name[1..]);
        }
        aliases.push('}');
    }
    for (accepted, rejected) in [
        (format!("{roots}x"), format!(r"\sqrt {roots}x")),
        (
            format!(r"{aliases}\{}", "a".repeat(64)),
            format!(r"{aliases}\{}", "a".repeat(65)),
        ),
    ] {
        assert!(native(&accepted).contains("<mi>x</mi>"));
        assert!(render(&rejected, RenderConfig::default()).is_err());
    }
}

#[test]
fn invalid_or_excessive_inputs_stop_cleanly() {
    let repeated = r"\sqrt".repeat(300);
    let deep = format!(
        r"\def\x#1{{#1#1#1#1#1#1#1#1#1}}\x{{{}}}",
        "z".repeat(120000)
    );
    for input in [
        r"\newcommand{\a}[0][x]{b}",
        r"\newcommand{\a}[10]{b}",
        r"\newcommand{\a b}{x}",
        r"\char99999999999999999999999999",
        r"\char1",
        "\\text{before\u{0}after}",
        "\\textbf{a\u{ffff}b}",
        "\\operatorname{\u{fffe}}",
        r"\charα",
        r"\color{#xαabc}",
        r"\genfrac{ab}{}{}{}{a}{b}",
        r"\begin{alignat}{32768}x\end{alignat}",
        r"\def\a{\a}\a",
        r"\def\a{\sqrt\a}\a",
        &repeated,
        &deep,
    ] {
        assert!(
            render(input, RenderConfig::default()).is_err(),
            "{:.72}",
            input
        );
    }
    assert!(native("\\kern1em\u{2003}x").contains("<mi>x</mi>"));
    assert!(native(&("% comment\n".repeat(20000) + "x")).contains("<mi>x</mi>"));
}

fn events(events: Vec<Event<'_>>) -> io::Result<String> {
    let mut bytes = Vec::new();
    write_mathml_strict(
        &mut bytes,
        events.into_iter().map(Ok::<_, io::Error>),
        RenderConfig::default(),
    )?;
    Ok(String::from_utf8(bytes).unwrap())
}
#[test]
fn strict_output_requires_complete_operands_and_valid_alignment() {
    let one = Event::Content(Content::Number("1"));
    let fraction = Event::Visual(Visual::Fraction(None));
    let change = Event::StateChange(StateChange::Style(Style::Display));
    assert!(events(vec![fraction.clone(), change.clone(), one.clone()]).is_err());
    assert!(events(vec![fraction, one.clone(), change, one]).is_ok());
    let align = Event::EnvironmentFlow(EnvironmentFlow::Alignment);
    for group in [
        Grouping::Cases { left: true },
        Grouping::Split,
        Grouping::Alignedat { pairs: 1 },
    ] {
        assert!(events(vec![
            Event::Begin(group),
            align.clone(),
            align.clone(),
            Event::End
        ])
        .is_err());
    }
    assert!(events(vec![Event::End]).is_err());
    assert!(events(vec![Event::Begin(Grouping::Normal)]).is_err());
    assert!(events(vec![align]).is_err());
}

#[test]
fn parser_error_discards_partial_instructions_and_recovery_balances_tags() {
    let storage = Storage::new();
    let mut events = Parser::new(r"\frac{a}\unknown", &storage);
    let mut buf = String::from("prefix");
    push_mathml(&mut buf, events.by_ref(), Default::default()).unwrap();
    assert!(buf.starts_with("prefix<math") && buf.ends_with("</math>"));
    assert!(buf.contains("<merror"));
    assert_eq!(
        buf.matches("<mfrac").count(),
        buf.matches("</mfrac>").count()
    );
    let mut out = String::new();
    push_mathml(
        &mut out,
        Parser::new(r"\frac{1}{}", &storage),
        Default::default(),
    )
    .unwrap();
    assert!(out.ends_with("</mfrac></math>"));
}
