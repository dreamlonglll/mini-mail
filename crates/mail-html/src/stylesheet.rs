//! 样式表的上限：挡掉会让 Stylo 栈溢出或长时间卡住的写法。
//!
//! - **变量链**：`--a:var(--b);--b:var(--c)…` 逐个递归替换，链太长就栈溢出，整个进程直接退出。
//! - **兄弟选择器**：`b~i` 要往前逐个找兄弟，而 Blitz 每走一步都从头数一遍自己排第几个，
//!   所以同级元素多了耗时按立方涨：实测一条 `b~i` 加 5000 个同级元素就要 9 秒。
//!
//! 样式表的来源有 `<style>`、`style` 属性，以及 `cid:`、`data:`、远程的外链样式表，合在一起算。
//! 括号嵌套不用管，cssparser 自己限制在 75 层以内。

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use anyhow::{Result, anyhow, bail};
use blitz_dom::{BaseDocument, local_name};
use cssparser::{ParseError, Parser, Token};

/// 引用了其他变量的自定义属性最多几个。它们全部首尾相接时，8 MB 栈上约 7900 个溢出。
const MAX_VARIABLE_LINKS: usize = 1000;

/// 一个元素最多几个带括号的属性。`attr()` 可以取属性的值来用，而那个值里又可以写 `attr()`，
/// 同样会首尾相接成链，但只限同一个元素：8 MB 栈上约 6200 个溢出。
const MAX_ATTRIBUTE_LINKS: usize = 1000;

/// 匹配兄弟选择器最多数多少次位置。实测每 10 亿次约 0.45 秒。
const MAX_SIBLING_STEPS: f64 = 5e9;

/// 一封邮件的样式表总量。正文解析、外链样式表到达（可能在后台线程）时各自往里加。
#[derive(Default)]
pub(crate) struct CssBudget(Mutex<Spent>);

#[derive(Default)]
struct Spent {
    variable_links: usize,
    sibling_steps: f64,
    /// 正文解析完才知道元素怎么分布，在那之前到达的先记着。
    waiting: Vec<Sibling>,
    shape: Option<Shape>,
}

impl CssBudget {
    /// 记入一份样式表；加上它就超限时返回错误，这份不能用。
    pub(crate) fn admit(&self, css: &str) -> Result<()> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .add(scan(css)?)
    }

    /// 正文解析完、排版之前，检查正文自带的样式和已经到达的外链样式表。
    pub(crate) fn check_document(&self, doc: &BaseDocument) -> Result<()> {
        let mut spent = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        spent.shape = Some(Shape::of(doc));
        let waiting = Cost {
            siblings: std::mem::take(&mut spent.waiting),
            ..Cost::default()
        };
        spent.add(waiting)?;
        let mut pending = vec![doc.root_node().id];
        while let Some(node) = pending.pop().and_then(|id| doc.get_node(id)) {
            pending.extend(node.children.iter().copied());
            let Some(element) = node.element_data() else {
                continue;
            };
            let linked = element.attrs().iter().filter(|a| a.value.contains('('));
            if linked.count() > MAX_ATTRIBUTE_LINKS {
                bail!("一个元素有超过 {MAX_ATTRIBUTE_LINKS} 个带括号的属性");
            }
            if &*element.name.local == "style" {
                spent.add(scan(&node.text_content())?)?;
            }
            // 没有括号就不会引用变量，绝大多数 `style` 属性到这里就够了。
            if let Some(style) = node.attr(local_name!("style"))
                && style.contains('(')
            {
                spent.add(scan(style)?)?;
            }
        }
        Ok(())
    }
}

impl Spent {
    fn add(&mut self, cost: Cost) -> Result<()> {
        let links = self.variable_links + cost.variable_links;
        if links > MAX_VARIABLE_LINKS {
            bail!("样式表里有 {links} 个互相引用的变量，超过上限 {MAX_VARIABLE_LINKS}");
        }
        if let Some(shape) = &self.shape {
            let steps = self.sibling_steps
                + cost
                    .siblings
                    .iter()
                    .map(|sibling| shape.steps(sibling))
                    .sum::<f64>();
            if steps > MAX_SIBLING_STEPS {
                bail!("匹配兄弟选择器约需 {steps:.1e} 步，超过上限 {MAX_SIBLING_STEPS:.0e}");
            }
            self.sibling_steps = steps;
        } else {
            self.waiting.extend(cost.siblings);
        }
        self.variable_links = links;
        Ok(())
    }
}

/// 一份样式表里要计入上限的内容。
#[derive(Default)]
struct Cost {
    variable_links: usize,
    siblings: Vec<Sibling>,
}

/// 选择器里的一个兄弟组合符（`~` 或 `+`）。
#[derive(Clone, Debug, Default, PartialEq)]
struct Sibling {
    /// 右边那个元素至少要满足的条件：`div`、`.类名`、`#id`；认不出来时为 `None`，按所有元素算。
    subject: Option<String>,
    /// `+` 只往前看一个，`~` 要一直往前找。
    adjacent: bool,
    /// 右边还有后代 / 子元素组合符，或者写在 `:is()` 之类的括号里：每个后代都可能触发一次查找。
    from_descendants: bool,
    /// 外面还套着几层兄弟查找，每一步都要把它重算一遍。
    outer: i32,
}

/// 元素在文档里怎么分布，用来估算兄弟查找的步数。
struct Shape {
    by_subject: HashMap<String, Steps>,
    all: Steps,
    /// 单个元素往前找到头的最多步数。
    longest: f64,
}

/// 满足某个条件的元素全部往前找一遍的步数。
#[derive(Clone, Copy, Default)]
struct Steps {
    /// 找到头（`~`），只由元素自己触发。
    all: f64,
    /// 找到头，由它的每个后代各触发一次。
    all_from_descendants: f64,
    /// 只看前一个（`+`）。
    one: f64,
    one_from_descendants: f64,
}

impl Steps {
    /// 计入一个排在第 `index` 位、连自己共 `subtree` 个元素的元素。
    fn add(&mut self, index: f64, subtree: f64) {
        let all = index * (index + 1.0) / 2.0;
        self.all += all;
        self.all_from_descendants += all * subtree;
        self.one += index;
        self.one_from_descendants += index * subtree;
    }
}

impl Shape {
    fn of(doc: &BaseDocument) -> Shape {
        // 先序排列，父元素总在子元素前面：(节点, 排第几个, 父元素在表里的位置)。
        let mut order = Vec::new();
        let mut pending = vec![(doc.root_node().id, 0, 0)];
        while let Some((id, index, parent)) = pending.pop() {
            let Some(node) = doc.get_node(id) else {
                continue;
            };
            let at = order.len();
            order.push((node, index, parent));
            // Blitz 数位置时连文字、注释一起数。
            pending.extend(
                node.children
                    .iter()
                    .enumerate()
                    .filter(|&(_, &child)| doc.get_node(child).is_some_and(|n| n.is_element()))
                    .map(|(index, &child)| (child, index, at)),
            );
        }
        let mut subtree = vec![1.0; order.len()];
        for at in (1..order.len()).rev() {
            subtree[order[at].2] += subtree[at];
        }

        let mut shape = Shape {
            by_subject: HashMap::new(),
            all: Steps::default(),
            longest: 0.0,
        };
        for (&(node, index, _), subtree) in order.iter().zip(subtree) {
            let Some(element) = node.element_data() else {
                continue;
            };
            let index = index as f64;
            shape.all.add(index, subtree);
            shape.longest = shape.longest.max(index * (index + 1.0) / 2.0);
            let classes = node.attr(local_name!("class")).unwrap_or_default();
            let subjects = std::iter::once(element.name.local.to_string())
                .chain(classes.split_ascii_whitespace().map(|c| format!(".{c}")))
                .chain(node.attr(local_name!("id")).map(|id| format!("#{id}")));
            for subject in subjects {
                shape
                    .by_subject
                    .entry(subject.to_ascii_lowercase())
                    .or_default()
                    .add(index, subtree);
            }
        }
        shape
    }

    fn steps(&self, sibling: &Sibling) -> f64 {
        let steps = match &sibling.subject {
            Some(subject) => self.by_subject.get(subject).copied().unwrap_or_default(),
            None => self.all,
        };
        let once = match (sibling.adjacent, sibling.from_descendants) {
            (false, false) => steps.all,
            (false, true) => steps.all_from_descendants,
            (true, false) => steps.one,
            (true, true) => steps.one_from_descendants,
        };
        once * self.longest.max(1.0).powi(sibling.outer)
    }
}

fn scan(css: &str) -> Result<Cost> {
    let mut cost = Cost::default();
    scan_block(&mut Parser::new(css), false, 0, &mut cost)
        .map_err(|_| anyhow!("样式表里的括号嵌套太深"))?;
    Ok(cost)
}

/// 扫描一层规则或声明。`in_variable`：正处在自定义属性的值里。`outer`：外层规则套了几层兄弟查找。
///
/// 不区分规则和声明：`{` 之前的都当选择器记，遇到 `;` 说明是声明，丢掉重来。
/// 只会因为嵌套超过 cssparser 的上限而出错。
fn scan_block<'i>(
    input: &mut Parser<'i>,
    in_variable: bool,
    outer: i32,
    cost: &mut Cost,
) -> Result<(), ParseError<()>> {
    let mut selectors = Selectors::default();
    // 当前这一条是不是自定义属性的声明：以 `--名字` 和冒号开头。
    let mut variable = in_variable;
    let mut before = Statement::Start;
    while let Ok(token) = input.next_including_whitespace() {
        let token = token.clone();
        before = match (&before, &token) {
            (_, Token::Semicolon) => {
                selectors = Selectors::default();
                variable = in_variable;
                Statement::Start
            }
            (Statement::Start, Token::WhiteSpace(_)) => Statement::Start,
            (Statement::Start, Token::Ident(name)) if name.starts_with("--") => Statement::Name,
            (Statement::Name, Token::WhiteSpace(_)) => Statement::Name,
            (Statement::Name, Token::Colon) => {
                variable = true;
                Statement::Rest
            }
            _ => Statement::Rest,
        };
        match &token {
            Token::CurlyBracketBlock => {
                let siblings = std::mem::take(&mut selectors).finish();
                let nested = siblings.iter().map(|s| s.outer + 1).max().unwrap_or(0);
                cost.siblings.extend(siblings.into_iter().map(|s| Sibling {
                    outer: s.outer + outer,
                    ..s
                }));
                input.parse_nested_block(|input| {
                    scan_block(input, variable, outer + nested, cost)
                })?;
                if !variable {
                    before = Statement::Start;
                }
            }
            Token::Function(name) => {
                if variable && is_one_of(name, &["var", "attr", "env"]) {
                    cost.variable_links += 1;
                }
                let inner =
                    input.parse_nested_block(|input| scan_function(input, name, variable, cost))?;
                selectors.function(inner);
            }
            Token::ParenthesisBlock | Token::SquareBracketBlock => {
                input.parse_nested_block(|input| scan_function(input, "", variable, cost))?;
                selectors.other();
            }
            _ => selectors.token(&token),
        }
    }
    Ok(())
}

enum Statement {
    Start,
    /// 读到了开头的 `--名字`。
    Name,
    Rest,
}

/// 扫描括号里的内容，返回其中的兄弟组合符。
fn scan_function<'i>(
    input: &mut Parser<'i>,
    name: &str,
    in_variable: bool,
    cost: &mut Cost,
) -> Result<Vec<Sibling>, ParseError<()>> {
    // `:nth-child(2n + 1 of 选择器)`：`of` 之前的加号是算式。
    let mut formula = name
        .get(..4)
        .is_some_and(|start| start.eq_ignore_ascii_case("nth-"));
    let mut selectors = Selectors::default();
    while let Ok(token) = input.next_including_whitespace() {
        let token = token.clone();
        match &token {
            Token::Function(name) => {
                if in_variable && is_one_of(name, &["var", "attr", "env"]) {
                    cost.variable_links += 1;
                }
                let inner = input
                    .parse_nested_block(|input| scan_function(input, name, in_variable, cost))?;
                selectors.function(inner);
            }
            Token::ParenthesisBlock | Token::SquareBracketBlock | Token::CurlyBracketBlock => {
                input.parse_nested_block(|input| scan_function(input, "", in_variable, cost))?;
                selectors.other();
            }
            Token::Ident(word) if formula && word.eq_ignore_ascii_case("of") => {
                formula = false;
                selectors = Selectors::default();
            }
            _ => selectors.token(&token),
        }
    }
    if formula {
        return Ok(Vec::new());
    }
    let mut siblings = selectors.finish();
    for sibling in &mut siblings {
        sibling.from_descendants = true;
        // `:has(~ b)` 是从外面的元素往后找，`b` 不是出发点。
        if name.eq_ignore_ascii_case("has") {
            sibling.subject = None;
        }
    }
    Ok(siblings)
}

/// 从左到右读一组逗号分隔的选择器，记下其中的兄弟组合符。
#[derive(Default)]
struct Selectors {
    done: Vec<Sibling>,
    /// 当前这个选择器自己的，和它里面 `:is()` 等括号里的。
    current: Vec<Sibling>,
    inner: Vec<Sibling>,
    part: Part,
    /// 前面有空白：后面若不是组合符，这个空白就是后代组合符。
    space: bool,
}

/// 读到了一个元素的哪一部分。
#[derive(Clone, Copy, Default, PartialEq)]
enum Part {
    /// 还没开始（选择器开头，或刚过组合符）。
    #[default]
    Start,
    /// 开头是一个点，等类名。
    Dot,
    Rest,
}

impl Selectors {
    fn token(&mut self, token: &Token) {
        match token {
            Token::WhiteSpace(_) => self.space = true,
            Token::Comma => self.end_selector(),
            Token::Delim(c @ ('~' | '+')) => {
                self.current.push(Sibling {
                    adjacent: *c == '+',
                    ..Sibling::default()
                });
                self.part = Part::Start;
                self.space = false;
            }
            Token::Delim('>') => self.descend(),
            Token::Delim('.') => {
                self.begin();
                self.part = match self.part {
                    Part::Start => Part::Dot,
                    _ => Part::Rest,
                };
            }
            Token::Ident(name) => {
                self.begin();
                match self.part {
                    Part::Start => self.subject(name.to_string()),
                    Part::Dot => self.subject(format!(".{name}")),
                    Part::Rest => {}
                }
                self.part = Part::Rest;
            }
            Token::IDHash(name) | Token::Hash(name) => {
                self.begin();
                if self.part == Part::Start {
                    self.subject(format!("#{name}"));
                }
                self.part = Part::Rest;
            }
            // 刚才读到的是命名空间前缀，不是标签名。
            Token::Delim('|') => {
                self.begin();
                if let Some(sibling) = self.current.last_mut() {
                    sibling.subject = None;
                }
                self.part = Part::Rest;
            }
            _ => self.other(),
        }
    }

    /// 元素的其余部分：伪类、属性条件等。
    fn other(&mut self) {
        self.begin();
        self.part = Part::Rest;
    }

    fn function(&mut self, inner: Vec<Sibling>) {
        self.other();
        self.inner.extend(inner);
    }

    /// 读到属于某个元素的内容；前面的空白是后代组合符时，先换到下一个元素。
    fn begin(&mut self) {
        if std::mem::take(&mut self.space) && self.part != Part::Start {
            self.descend();
        }
    }

    fn descend(&mut self) {
        for sibling in &mut self.current {
            sibling.from_descendants = true;
        }
        self.part = Part::Start;
        self.space = false;
    }

    /// 只有组合符右边的那个元素要记：条件取它的第一项。
    fn subject(&mut self, subject: String) {
        if let Some(sibling) = self.current.last_mut()
            && !sibling.from_descendants
        {
            sibling.subject = Some(subject.to_ascii_lowercase());
        }
    }

    fn end_selector(&mut self) {
        let outer = i32::from(!self.current.is_empty());
        self.done.append(&mut self.current);
        self.done.extend(self.inner.drain(..).map(|s| Sibling {
            outer: s.outer + outer,
            ..s
        }));
        self.part = Part::Start;
        self.space = false;
    }

    fn finish(mut self) -> Vec<Sibling> {
        self.end_selector();
        self.done
    }
}

fn is_one_of(name: &str, names: &[&str]) -> bool {
    names.iter().any(|n| n.eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use blitz_dom::DocumentConfig;
    use blitz_html::HtmlDocument;

    /// 每个兄弟组合符记成 `条件 + ~/+ + 后代标记(>) + 外层数`。
    fn siblings(css: &str) -> Vec<String> {
        let mut found: Vec<_> = scan(css)
            .unwrap()
            .siblings
            .into_iter()
            .map(|s| {
                format!(
                    "{}{}{}{}",
                    s.subject.as_deref().unwrap_or("*"),
                    if s.adjacent { '+' } else { '~' },
                    if s.from_descendants { ">" } else { "" },
                    s.outer
                )
            })
            .collect();
        found.sort();
        found
    }

    fn check(html: &str) -> Result<()> {
        let config = DocumentConfig {
            ua_stylesheets: Vec::new(),
            ..DocumentConfig::default()
        };
        CssBudget::default().check_document(&HtmlDocument::from_html(html, config))
    }

    #[test]
    fn sibling_combinators_are_found() {
        for (css, expected) in [
            ("p{color:red} a b > c{}", vec![]),
            ("b~i{}", vec!["i~0"]),
            ("b ~ i.x:hover , u+.Body{}", vec![".body+0", "i~0"]),
            ("div > u ~ div .x{}", vec!["div~>0"]),
            ("a ~ #Id > p{}", vec!["#id~>0"]),
            ("a ~ [x], a ~ *, a ~ :not(.b){}", vec!["*~0", "*~0", "*~0"]),
            ("a ~ svg|rect{}", vec!["*~0"]),
            ("a ~ b ~ c{}", vec!["b~0", "c~0"]),
            ("@media (min-width:1px){b~i{}}", vec!["i~0"]),
            (":is(b~i) i{}", vec!["i~>0"]),
            (":is(b~i) ~ u{}", vec!["i~>1", "u~0"]),
            ("p:has(~ b){}", vec!["*~>0"]),
            ("b~i{color:red; & ~ u{}}", vec!["i~0", "u~1"]),
            // 只是长得像。
            (
                "tr:nth-child(2n + 1){} a[x~=y]{} p{width:calc(1px + 2px);--a:b ~ c}",
                vec![],
            ),
            ("a:nth-child(2n + 1 of b ~ i){}", vec!["i~>0"]),
            ("/* b~i{} */ p::after{content:'b~i{}'}", vec![]),
        ] {
            assert_eq!(siblings(css), expected, "{css}");
        }
    }

    #[test]
    fn only_variables_that_use_other_variables_count() {
        for (css, expected) in [
            ("p{--a:1px;width:var(--a);color:var(--b, var(--c))}", 0),
            ("--a:var(--b)", 1),
            (
                "p{--a : var(--b) var(--c);color:red;--d:calc(1px + VAR(--e))}",
                3,
            ),
            ("p{--a:{x:var(--b)} var(--c)}", 2),
            // 用转义写的 `--a:var(--b)`。
            (r"p{\2d\2d a:v\61r(--b)}", 1),
            ("p{--a:'var(--b)';/* --a:var(--b) */}", 0),
        ] {
            assert_eq!(scan(css).unwrap().variable_links, expected, "{css}");
        }
    }

    #[test]
    fn long_variable_chains_are_refused_wherever_they_are() {
        let chain = |from: usize, n: usize| -> String {
            (from..from + n)
                .map(|i| format!("--v{i}:var(--v{});", i + 1))
                .collect()
        };
        assert!(check(&format!("<style>p{{{}}}</style>", chain(0, 500))).is_ok());
        assert!(check(&format!("<style>p{{{}}}</style>", chain(0, 5000))).is_err());
        assert!(check(&format!("<p style='{}'>x</p>", chain(0, 5000))).is_err());
        // 拆到好几处，加起来算。
        let pieces: String = (0..20)
            .map(|i| format!("<style>p{{{}}}</style>", chain(i * 100, 100)))
            .collect();
        assert!(check(&pieces).is_err());
        let budget = CssBudget::default();
        for i in 0..10 {
            budget
                .admit(&format!("p{{{}}}", chain(i * 100, 100)))
                .unwrap();
        }
        assert!(budget.admit("p{--a:var(--b)}").is_err());
        budget.admit("p{color:red}").unwrap();
    }

    #[test]
    fn long_attribute_chains_are_refused() {
        let mail = |n: usize| {
            let attrs: String = (0..n)
                .map(|i| format!(" data-v{i}='attr(data-v{} type(*))'", i + 1))
                .collect();
            check(&format!(
                "<p{attrs} style='height:attr(data-v0 type(*))'>x</p>"
            ))
        };
        assert!(mail(500).is_ok());
        assert!(mail(5000).is_err());
        // 分散在各个元素上的不会连起来。
        assert!(
            check(&"<a title='说明（1）(2)' href='https://e.example/(a)'>x</a>".repeat(3000))
                .is_ok()
        );
    }

    #[test]
    fn sibling_selectors_are_weighed_against_the_mail() {
        let mail = |css: &str, n: usize| {
            check(&format!(
                "<style>{css}</style><div>{}</div>",
                "<i class=a></i>".repeat(n)
            ))
        };
        for css in [
            "b~i{}",
            ".b ~ .a{}",
            "b ~ :hover{}",
            "@media all{b~i{}}",
            ":is(b~i) i{}",
        ] {
            assert!(mail(css, 200).is_ok(), "{css}");
            assert!(mail(css, 5000).is_err(), "{css}");
        }
        assert!(mail(&"b~i{}".repeat(200), 2000).is_err());
        assert!(
            mail(&vec!["i"; 3000].join("~"), 3000).is_ok(),
            "没有规则体，不是选择器"
        );
        assert!(mail(&format!("{}{{}}", vec!["i"; 3000].join("~")), 3000).is_err());
        assert!(mail(&format!("{}{{}}", vec!["i"; 3000].join("+")), 3000).is_err());
        assert!(
            mail(":is(:is(:is(b~i)~i)~i)~i{}", 200).is_err(),
            "一层套一层"
        );
        assert!(mail("b~i{& ~ i{& ~ i{& ~ i{}}}}", 200).is_err());
        // 每个后代都要替它的上级找一遍。
        let far = format!(
            "<style>b~u p{{}}</style><div>{}<u>{}</u></div>",
            "<i></i>".repeat(3000),
            "<s><p></p></s>".repeat(3000)
        );
        assert!(check(&far).is_err());
    }

    #[test]
    fn ordinary_mails_pass() {
        // 上千行的报表，加上营销邮件常见的兼容写法和用复选框做的交互。
        let hacks = "u + .body .full{width:100%} div > u ~ div .gmail{min-width:320px} \
                     tr + tr td{border-top:1px solid} .row ~ .total{color:red}";
        let toggles: String = (0..200)
            .map(|i| format!("#t{i}:checked ~ .panel{i} .item{{display:block}}"))
            .collect();
        let rows = "<tr class=row>\n<td>甲</td>\n<td>乙</td>\n</tr>\n".repeat(1500);
        check(&format!(
            "<style>{hacks}{toggles}</style><body class=body><div><table>{rows}</table></div>\
             <div>{}</div></body>",
            (0..200)
                .map(|i| format!("<input id=t{i}><div class=panel{i}><p class=item>x</p></div>"))
                .collect::<String>()
        ))
        .unwrap();
    }

    #[test]
    fn stylesheet_arriving_before_the_mail_is_parsed_is_weighed_later() {
        let html = format!("<div>{}</div>", "<i></i>".repeat(5000));
        let doc = HtmlDocument::from_html(&html, DocumentConfig::default());
        let early = CssBudget::default();
        early.admit("b~i{}").unwrap();
        assert!(early.check_document(&doc).is_err());

        let late = CssBudget::default();
        late.check_document(&doc).unwrap();
        assert!(late.admit("b~i{}").is_err());
        late.admit("b~u{}").unwrap();
    }
}
