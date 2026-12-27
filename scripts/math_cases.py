"""Extended LaTeX fixtures, grouped by the feature under test."""


def extended():
    cases = []

    def add(group, tex, **checks):
        cases.append(dict(id=group + "/" + tex, group=group, tex=tex, **checks))

    def commands(group, names, template="@", **checks):
        for name in names.split():
            add(group, template.replace("@", "\\" + name), **checks)

    commands("greek", """
        alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi pi rho sigma tau upsilon
        phi chi psi omega omicron Alpha Beta Gamma Delta Epsilon Zeta Eta Theta Iota Kappa Lambda Mu Nu Xi
        Pi Rho Sigma Tau Upsilon Phi Chi Psi Omega Omicron varepsilon vartheta varkappa varrho varsigma
        varpi varphi varGamma varDelta varTheta varLambda varXi varPi varSigma varUpsilon varPhi varPsi
        varOmega
    """)
    commands("symbol", """
        aleph beth gimel daleth digamma eth ell nabla partial Finv Game hbar hslash imath jmath Im Re wp
        Bbbk Angstrom backepsilon ldots dotso dotsc cdots dotsi dotsm dotsb idotsin ddots iddots vdots
        mathellipsis infty checkmark ballotx dagger dag ddagger ddag angle measuredangle lq Box
        sphericalangle square top rq blacksquare bot triangledown Bot triangleleft triangleright cent
        colon ratio vcentcolon bigtriangledown pounds mathsterling bigtriangleup blacktriangle
        blacktriangledown yen blacktriangleleft euro blacktriangleright Diamond degree lozenge
        blacklozenge mho bigstar diagdown maltese diagup P clubsuit varclubsuit S diamondsuit
        vardiamondsuit copyright heartsuit varheartsuit circledR spadesuit varspadesuit circledS female
        male astrosun sun leftmoon rightmoon smiley Earth flat standardstate natural sharp permil QED
        lightning diameter leftouterjoin rightouterjoin concavediamond concavediamondtickleft
        concavediamondtickright fullouterjoin triangle vartriangle whitesquaretickleft
        whitesquaretickright prime dprime trprime qprime backprime backdprime backtrprime forall exists
        complement nexists neg lnot emptyset varnothing
    """)
    commands("relation", """
        therefore because subset supset strictif strictfi mapsto implies mid to impliedby in isin ni gets
        iff notni eqcirc lessgtr smile sincoh eqcolon minuscolon lesssim sqsubset ll sqsubseteq eqqcolon
        lll sqsupset llless sqsupseteq approx eqdef lt stareq approxeq eqsim measeq Subset arceq
        eqslantgtr eqslantless models subseteq backcong equiv multimap subseteqq fallingdotseq
        multimapboth succ backsim frown multimapinv succapprox backsimeq ge origof succcurlyeq between geq
        owns succeq bumpeq geqq parallel succsim Bumpeq geqslant perp Supset circeq gg Perp coh ggg
        pitchfork supseteq gggtr prec supseteqq gt precapprox thickapprox gtrapprox preccurlyeq thicksim
        gtreqless preceq trianglelefteq coloneqq colonequals gtreqqless precsim triangleq Coloneqq
        coloncolonequals gtrless propto trianglerighteq gtrsim questeq varpropto imageof cong risingdotseq
        vartriangleleft curlyeqprec scoh vartriangleright curlyeqsucc le vdash dashv leq vDash dblcolon
        coloncolon leqq sim Vdash doteq leqslant simeq Dash Doteq lessapprox Vvdash doteqdot lesseqgtr
        smallfrown veeeq eqeq lesseqqgtr wedgeq bowtie Join gnapprox ngeqslant nsubset nVdash gneq ngtr
        nsubseteq precnapprox gneqq nleq nsubseteqq precneqq gnsim nleqq nsucc precnsim nleqslant nsucceq
        subsetneq lnapprox nless nsupset subsetneqq lneq nmid nsupseteq succnapprox lneqq notin nsupseteqq
        succneqq lnsim ntriangleleft succnsim nparallel ntrianglelefteq supsetneq ncong nprec
        ntriangleright supsetneqq ne npreceq ntrianglerighteq neq nvdash ngeq nvDash ngeqq nsim nVDash
        circlearrowleft Leftrightarrow restriction circlearrowright leftrightarrows rightarrow
        curvearrowleft leftrightharpoons Rightarrow curvearrowright leftrightsquigarrow rightarrowtail
        dashleftarrow Lleftarrow rightharpoondown dashrightarrow longleftarrow rightharpoonup downarrow
        Longleftarrow rightleftarrows Downarrow longleftrightarrow rightleftharpoons downdownarrows
        Longleftrightarrow rightrightarrows downharpoonleft longmapsto rightsquigarrow downharpoonright
        longrightarrow Rrightarrow Longrightarrow Rsh hookleftarrow looparrowleft searrow hookrightarrow
        looparrowright swarrow Lsh mapsfrom twoheadleftarrow twoheadrightarrow leadsto nearrow uparrow
        leftarrow nleftarrow Uparrow Leftarrow nLeftarrow updownarrow leftarrowtail nleftrightarrow
        Updownarrow leftharpoondown nLeftrightarrow upharpoonleft leftharpoonup nrightarrow upharpoonright
        leftleftarrows nRightarrow upuparrows leftrightarrow nwarrow varsupsetneqq varsubsetneqq
        varsubsetneq varsupsetneq gvertneqq lvertneqq Eqcolon minuscoloncolon Eqqcolon approxcolon
        colonapprox approxcoloncolon Colonapprox coloncolonapprox coloneq colonminus Coloneq
        coloncolonminus colonsim Colonsim coloncolonsim shortmid shortparallel smallsmile nshortmid
        nshortparallel
    """)
    commands("binary", """
        land ldotp cdotp cdot centerdot circ bullet circledast circledcirc circleddash bigcirc
        leftthreetimes rhd lhd rightthreetimes rtimes ltimes leftmodels amalg ast asymp And with lor
        setminus Cup cup sqcup sqcap lessdot barwedge curlyvee curlywedge sslash div mp times boxdot
        divideontimes odot unlhd boxminus dotplus ominus unrhd boxplus doublebarwedge oplus uplus boxtimes
        doublecap otimes vee veebar Cap parr wedge cap gtrdot pm intercal wr circledvert blackhourglass
        circlehbar operp boxast boxbox oslash boxcircle diamond Otimes hourglass otimeshat triangletimes
        lozengeminus star obar obslash triangleminus odiv triangleplus circledequal ogreaterthan
        circledparallel olessthan smallsetminus
    """)
    commands("delimiter", """
        lparen rparen llparenthesis rrparenthesis lgroup rgroup lbrack rbrack lBrack rBrack { lbrace }
        rbrace lBrace rBrace langle rangle lAngle rAngle llangle rrangle lfloor rfloor lceil rceil
        ulcorner urcorner llcorner lrcorner lmoustache rmoustache backslash vert lvert rvert | Vert lVert
        rVert
    """)
    commands("delimiter", "uparrow Uparrow downarrow Downarrow updownarrow Updownarrow",
             r"\left@ \frac{1}{x} \right@", selector='mo[stretchy="true"] + mfrac + mo[stretchy="true"]')
    commands("escape", "# % & $ _")
    commands("function", """
        arccos cos csc exp ker sinh arcsin cosh deg lg ln arctan cot det hom log sec tan arg coth dim sin
        tanh sgn
    """, "@ x")
    commands("operator", """
        sum prod coprod bigvee bigwedge bigcup bigcap biguplus bigoplus bigotimes bigodot bigsqcup
        bigsqcap bigtimes intop int iint iiint iiiint intcap intcup oint varointclockwise intclockwise
        oiint pointint rppolint scpolint oiiint intlarhk sqint intx intbar intBar fint smallint lim Pr sup
        max inf gcd min liminf limsup
    """, "@_{k=1}^n x")
    commands("accent", """
        acute bar overline breve check dot ddot grave hat tilde vec mathring overleftarrow overrightarrow
        Overrightarrow overleftrightarrow overleftharpoon overrightharpoon widecheck widehat widetilde
        wideparen overparen underbar underline underleftarrow underrightarrow underleftrightarrow
        overgroup undergroup overbrace underbrace underparen overbracket underbracket
    """, "@{abc}", control="abc")
    commands("font", """
        boldsymbol mathit symit mathrm symrm mathup symup mathtt symtt mathbb symbb mathbbit symbbit
        mathfrak symfrak mathbfcal symbfcal mathsfit symsfit mathbfit symbfit mathbffrak symbffrak
        mathbfsfup symbfsfup mathbfsfit symbfsfit mathnormal symnormal mathbf symbf mathbfup symbfup
        mathcal symcal mathscr symscr mathsf symsf mathsfup symsfup
    """, "@{Axy2}", control="Axy2")
    commands("font", "bf cal it rm sf tt", "{@ Axy2}", control="Axy2")
    commands("text", "text textrm textbf textit textsf texttt", "@{Word 42}", control=r"\text{Word 42}")
    commands("style", "displaystyle textstyle scriptstyle scriptscriptstyle", r"{@ \frac{x}{y}}")
    commands("atom", "mathord mathbin mathrel mathopen mathclose mathpunct mathinner mathop", "a@{+}b")
    commands("size", "big bigl bigr bigm Big Bigl Bigr Bigm bigg biggl biggr biggm Bigg Biggl Biggr Biggm",
             "@(", control="(", different=True)
    commands("space", """
        , thinspace > : medspace ; thickspace enspace quad qquad mathstrut strut ! negthinspace
        negmedspace negthickspace nobreakspace ~
    """, "a@ b", control="ab")
    commands("fraction", "frac cfrac dfrac tfrac binom dbinom tbinom", "@{a}{b}", selector="mfrac")
    commands("stack", "overset underset stackrel", "@{a}{b}")
    commands("arrow", "xleftarrow xrightarrow", "a@[k]{n}b", selector="munderover")

    for name in """array darray matrix matrix* smallmatrix pmatrix pmatrix* bmatrix bmatrix*
                   vmatrix vmatrix* Vmatrix Vmatrix* Bmatrix Bmatrix* cases dcases rcases drcases
                   equation equation* align align* aligned gather gather* gathered alignat alignat*
                   alignedat subarray multline split""".split():
        body = r"a&b\\c&d"
        if name in ("array", "darray"):
            body = r"{l|r}\hline a&b\\\hdashline c&d"
        elif name in ("pmatrix", "smallmatrix"):
            body = r"a&b&c\\d&e&f"
        elif name.startswith("equation"):
            body = "a=b"
        elif name.startswith("gather") or name == "multline":
            body = r"a=b\\c=d"
        elif name == "subarray":
            body = r"{c}a\\b"
        elif name in ("alignat", "alignat*", "alignedat"):
            body = r"{1}a&=b\\c&=d"
        elif "cases" in name:
            body = r"x&x>0\\-x&x\le0"
        elif name.endswith("*") and "matrix" in name:
            body = "[r]" + body
        add("environment", r"\begin{" + name + "}" + body + r"\end{" + name + "}", selector="mtable")

    for group, samples in {
        "operator": (r"\operatorname{rank}(A)", r"\operatorname*{argmax}_{x} f(x)",
                     r"\sum\nolimits_{i=1}^{n} x_i", r"\int\limits_0^1 x\,dx",
                     r"a\bmod b", r"x\pmod{7}", r"a\dots,b", r"a+\dots+b"),
        "script": ("x_i^2", "x^2_i", "x_{a_b}^{c^d}", "{}_1^2 X_3^4", "f''(x)", r"\sideset{_a^b}{_c^d}\sum"),
        "group": (r"\begingroup x+y\endgroup", r"\left(\frac{a}{b}\right)",
                  r"\left. x\right|_0^1", r"\left\{x\middle|x>0\right\}", r"\char65", r"x\relax y"),
        "fraction": (r"\genfrac{(}{)}{0pt}{0}{n}{k}", r"\frac{1}{1+\frac{1}{x}}",
                     r"\sqrt[3]{x+y}", r"\surd x"),
        "stack": (r"\buildrel{a}\over{=}", r"\sum_{\substack{i=1\\j=2}}^n x",
                  r"\underbrace{a+b+c}_{n}", r"\overbrace{a+b+c}^{n}"),
        "color": (r"{\color{red}x}+y", r"\textcolor{BlueGreen}{x}", r"\colorbox{yellow}{A}",
                  r"\fcolorbox{red}{yellow}{x}"),
        "macro": (r"\def\foo#1{#1^2}\foo{x}", r"\let\foo=\alpha\foo", r"\futurelet\foo ab\foo",
                  r"\newcommand{\foo}[1]{#1^2}\foo{x}", r"\newcommand{\foo}{a}\renewcommand{\foo}{b}\foo",
                  r"\providecommand{\foo}{x}\foo", r"\newcommand{\foo}[2][1]{#1+#2}\foo{z}"),
        "array": (r"\begin{matrix}a&b\cr c&d\end{matrix}", r"\begin{array}{c:c}a&b\\[4pt]c&d\end{array}"),
        "mixed": (r"x<y", r"0<t<1", r"\text{price < limit}", r"\text{ A }", r"a\text{ }b",
                  r"\not\in", r"\not{=}", r"\not\subseteq", r"\boxed{\cancel{x}}",
                  r"\boldsymbol{\alpha+\beta}", r"\mathbf{A}\mathbb{R}", r"\mathcal{H}\mathfrak{C}"),
    }.items():
        for tex in samples:
            add(group, tex)

    for space in (r"\kern1em", r"\hskip1em", r"\mkern6mu", r"\mskip6mu", r"\hspace{1em}",
                  r"\Space{1em}{1ex}{0pt}", r"\ ", "~"):
        add("space", "a" + space + "b", control="ab")

    for unit in "1em 1ex 12pt 1pc 12bp 2mm 0.3cm 0.2in 10dd 1cc 655360sp 18mu".split():
        add("dimension", r"a\kern{" + unit + "}b", control="ab")
    for tex in (r"\mathbbit{Ddeij}", r"\symbbit{Ddeij}", r"\mathbb{CHNPQRZ}",
                r"\mathcal{BEFHILMR}", r"\mathfrak{CHIRZ}", r"\mathit{hi}",
                r"\mathbf{\mu\pi\Gamma}", r"\mathbfit{\mu\pi\Gamma}"):
        add("alphabet", tex)
    for tex in (r"\begin{darray}{cc}a&b\\c&d\end{darray}",
                r"\begin{dcases}\frac12&x\\\frac34&y\end{dcases}",
                r"\begin{drcases}\frac12&x\\\frac34&y\end{drcases}",
                r"\begin{smallmatrix}\frac12&x\\\frac34&y\end{smallmatrix}"):
        add("array", tex, selector="mtable")
    for tex in (r"\genfrac(){0pt}{0}{n}{k}", r"\genfrac{}{}{}{}{x}{y}",
                r"\genfrac{\langle}{\rangle}{}{}{a}{b}", r"\cfrac{1}{1+\cfrac{1}{x}}"):
        add("fraction", tex, selector="mfrac")
    for tex in (r"\newcommand{\foo}{a}\foo", r"\newcommand{\foo}[0]{a}\foo",
                r"\newcommand{\foo}[0]{a}\renewcommand{\foo}[0]{b}\foo",
                r"\providecommand{\foo}[0]{x}\foo", r"\def\foo{a}\providecommand{\foo}[0]{b}\foo"):
        add("macro", tex)
    for tex, control in ((r"\not{\in}", r"\in"), (r"\not{a=b}", "{a=b}"),
                         (r"\not\equiv", r"\equiv"), (r"\boxed{x+y}", "{x+y}"),
                         (r"\cancel{\frac{x}{y}}", r"\frac{x}{y}"),
                         (r"\sideset{_1^2}{_3^4}\prod", r"\prod"),
                         (r"\overline{a+b+c}", "a+b+c"), (r"\underline{a+b+c}", "a+b+c")):
        add("decoration", tex, control=control)
    for command, letters in (
        (r"\mathcal", "𝒶𝒷𝒸𝒹ℯ𝒻ℊ𝒽𝒾𝒿𝓀𝓁𝓂𝓃ℴ𝓅𝓆𝓇𝓈𝓉𝓊𝓋𝓌𝓍𝓎𝓏"),
        (r"\mathbfcal", "".join(chr(0x1D4EA + i) for i in range(26))),
    ):
        for i in range(0, len(letters), 7):
            source = "abcdefghijklmnopqrstuvwxyz"[i:i+7]
            add("alphabet", command + "{" + source + "}", expected=letters[i:i+7])
    expected = {
        r"\mu": "μ", r"\Game": "⅁", r"\varnothing": "∅", r"\ast": "∗", r"\barwedge": "⊼",
        r"\mathfrak{CHIRZ}": "ℭℌℑℜℨ", r"\mathsfit{Axy2}": "𝘈𝘹𝘺2", r"\symsfit{Axy2}": "𝘈𝘹𝘺2",
        r"\mathbbit{Ddeij}": "ⅅⅆⅇⅈⅉ", r"\mathbf{\mu\pi\Gamma}": "𝛍𝛑𝚪",
        r"\mathbfit{\mu\pi\Gamma}": "𝝁𝝅𝜞", r"\mathbb{CHNPQRZ}": "ℂℍℕℙℚℝℤ",
        r"\sideset{_a^b}{_c^d}\sum": "∑cdab", r"\sideset{_1^2}{_3^4}\prod": "∏3412",
        r"a\ b": "a\u00a0b", "a~b": "a\u00a0b", r"a\~ b": "a\u00a0b",
        r"a\nobreakspace b": "a\u00a0b", r"a\text{ }b": "a\u00a0b",
    }
    for case in cases:
        if case["group"] == "space" and case["tex"].startswith((r"a\!", r"a\neg")):
            case["different"] = True
        if case["tex"] in expected:
            case["expected"] = expected[case["tex"]]
        if case["group"] == "accent" and case["tex"].startswith((r"\wide", r"\over", r"\Over", r"\under")):
            case["stretch"] = True
            if case["tex"].startswith((r"\widehat", r"\widecheck", r"\widetilde", r"\overline", r"\underline", r"\underbar")):
                case["min_coverage"] = 0.8
    for expr, selector in (
        (r"\frac{\sum_i x_i}{n}", "mfrac msub"),
        (r"\frac{1}{\displaystyle\sum_i x_i}", "mfrac munder"),
        (r"\textstyle\sum_i x_i", "msub"),
        (r"{\displaystyle{\lim_{x\to0}}}", "munder"),
        (r"\sum\limits_{k=1}^{\infty} k", "munderover"),
        (r"\prod\limits_{j=2}^{m} a_j", "munderover"),
        (r"\sum\nolimits_0^n i", "msubsup"),
        (r"x^{\sum_i a_i}", "msup msub"),
        (r"\sqrt[\sum_i x_i]{y}", "mroot msub"),
        (r"\boxed{\sum_{i=1}^n i}", ".math-box munderover"),
        (r"\begin{darray}{cc}\sum_i&\sum_i\\\sum_i&\sum_i\end{darray}", "mtr:nth-child(2) mtd:nth-child(2) munder"),
        (r"\begin{matrix}\sum_i&\sum_i\end{matrix}", "mtable msub"),
        (r"\begin{smallmatrix}a&b\\c&d\end{smallmatrix}", 'mtable[scriptlevel="1"]'),
        (r"f'(x)", "msup"),
        (r"x''_i", "msubsup"),
        (r"x_i''", "msubsup"),
        (r"f'^2", "msup mrow"),
        (r"(1,2.5,3)", "mn + mo + mn"),
        (r"\sin^2 x+\cos^2 x=1", "msup + mo"),
        (r"\left(\leftarrow\rightarrow\right)", "mrow mo"),
        (r"\left\{x\middle|\frac{x}{y}>1\right\}", "mrow mfrac"),
    ):
        add("structure", expr, selector=selector)
    for cmd in (r"\widecheck", r"\widetilde"):
        for arg in ("x", "x+y+z"):
            add("accent", cmd + "{" + arg + "}", stretch=True, min_coverage=0.8)
    for case in cases:
        if case["group"] in ("accent", "stack", "structure", "size"):
            case["fit"] = True
    return cases
