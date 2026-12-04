use std::{
    borrow::Cow,
    cell::RefCell,
    collections::BTreeMap,
    ffi::OsStr,
    fmt::{self, Write as FmtWrite},
    path::Path,
    sync::LazyLock,
};

use comrak::adapters::{SyntaxHighlightMeta, SyntaxHighlighterAdapter};
use tracing::{debug, error};
use tree_sitter_grammar_repository::{Grammar, Language};
use tree_sitter_highlight::{HighlightConfiguration, HighlightEvent, Highlighter};

thread_local! {
    static HIGHLIGHTER: RefCell<Highlighter> = RefCell::new(Highlighter::new());
}

macro_rules! count {
    () => (0);
    ($e:expr) => (1);
    ($e:expr, $($rest:expr),*) => (1 + count!($($rest),*));
}

macro_rules! define_classes {
    ($($name:literal => $class:literal),*,) => {
        static HIGHLIGHT_NAMES: [&str; count!($($name),*)] = [
            $($name),*
        ];

        static HIGHLIGHT_CLASSES: [&str; count!($($name),*)] = [
            $($class),*
        ];
    };
}

define_classes! {
"attribute" => "attribute",
"boolean" => "boolean",
"carriage-return" => "carriage-return",
"comment" => "comment",
"comment.documentation" => "comment documentation",
"constant" => "constant",
"constant.builtin" => "constant builtin",
"constructor" => "constructor",
"constructor.builtin" => "constructor builtin",
"embedded" => "embedded",
"error" => "error",
"escape" => "escape",
"function" => "function",
"function.builtin" => "function builtin",
"keyword" => "keyword",
"markup" => "markup",
"markup.bold" => "markup bold",
"markup.heading" => "markup heading",
"markup.italic" => "markup italic",
"markup.link" => "markup link",
"markup.link.url" => "markup link url",
"markup.list" => "markup list",
"markup.list.checked" => "markup list checked",
"markup.list.numbered" => "markup list numbered",
"markup.list.unchecked" => "markup list unchecked",
"markup.list.unnumbered" => "markup list unnumbered",
"markup.quote" => "markup quote",
"markup.raw" => "markup raw",
"markup.raw.block" => "markup raw block",
"markup.raw.inline" => "markup raw inline",
"markup.strikethrough" => "markup strikethrough",
"module" => "module",
"number" => "number",
"operator" => "operator",
"property" => "property",
"property.builtin" => "property builtin",
"punctuation" => "punctuation",
"punctuation.bracket" => "punctuation bracket",
"punctuation.delimiter" => "punctuation delimiter",
"punctuation.special" => "punctuation special",
"string" => "string",
"string.escape" => "string escape",
"string.regexp" => "string regexp",
"string.special" => "string special",
"string.special.symbol" => "string special symbol",
"tag" => "tag",
"type" => "type",
"type.builtin" => "type builtin",
"variable" => "variable",
"variable.builtin" => "variable builtin",
"variable.member" => "variable member",
"variable.parameter" => "variable parameter",}

pub fn prime_highlighters() {
    let _res = HIGHLIGHTER_CONFIGS.len();
}

static HIGHLIGHTER_CONFIGS: LazyLock<Vec<HighlightConfiguration>> = LazyLock::new(|| {
    Grammar::VARIANTS
        .iter()
        .copied()
        .map(Grammar::highlight_configuration_params)
        .map(|v| {
            let mut configuration = HighlightConfiguration::new(
                v.language.into(),
                v.name,
                v.highlights_query,
                v.injection_query,
                v.locals_query,
            )
            .unwrap_or_else(|e| panic!("bad query for {}: {e}", v.name));
            configuration.configure(&HIGHLIGHT_NAMES);
            configuration
        })
        .collect()
});

/// Returns the program that a `#!` line runs, e.g. `perl` for `#!/usr/bin/env -S perl -w`, or
/// `None` if `line` isn't a `#!` line.
fn shebang_interpreter(line: &str) -> Option<&str> {
    let mut words = line.strip_prefix("#!")?.split_whitespace();
    let program = words.next()?.rsplit('/').next()?;
    if program == "env" {
        // Skip env's options, e.g. `-S`
        return words.find(|word| !word.starts_with('-'));
    }
    Some(program)
}

/// Returns whether a line of a `*.pl` file has the `:-` of a Prolog directive or rule, before any
/// `#` (a Perl comment).
///
/// A directive's `:-` starts the line (`:- module(m, []).`), and a rule's `:-` follows its head
/// (`head(X) :- body(X).`, `main :- run.`). Perl has `:-` in places like `(?:-1)`, `$a ? 1 :-1`,
/// `${X:-y}` and `:-)`, which this doesn't take for Prolog.
fn has_prolog_neck(line: &str) -> bool {
    let code = line.split_once('#').map_or(line, |(code, _comment)| code);
    code.match_indices(":-").any(|(i, _)| {
        let before = code[..i].trim_end().chars().next_back();
        let after = code[i + 2..].chars().next();
        match before {
            None => after.is_none_or(|c| c.is_whitespace() || c.is_alphabetic()),
            Some(')') => true,
            Some(c) => (c.is_alphanumeric() || c == '_') && after.is_none_or(char::is_whitespace),
        }
    })
}

/// Guesses whether a `*.pl` file is Prolog rather than Perl.
///
/// A `#!` line that runs perl decides for Perl, and one that runs swipl or another Prolog decides
/// for Prolog. Otherwise, the file is Prolog if a line has a Prolog directive or rule (see
/// `has_prolog_neck`), and Perl if not, even if the file is Prolog with only facts
/// (`parent(tom, bob).`).
///
/// `content`: the file's text
fn is_prolog(content: &str) -> bool {
    if let Some(interpreter) = content.lines().next().and_then(shebang_interpreter) {
        if interpreter.starts_with("perl") {
            return false;
        }
        if interpreter == "swipl" || interpreter.contains("prolog") {
            return true;
        }
    }
    content.lines().any(has_prolog_neck)
}

/// Picks the language of a file.
///
/// `path`: the file's path in the repository's tree
/// `content`: the file's content
fn language_for_file(path: &Path, content: &str) -> Option<Language> {
    // Helix's languages.toml gives `*.pl` to both Prolog and Perl
    if path.extension() == Some(OsStr::new("pl")) {
        let name = if is_prolog(content) { "prolog" } else { "perl" };
        if let Some(language) = Language::from_name(name) {
            return Some(language);
        }
    }
    Language::from_file_name(path)
}

/// Picks the highlighter for a file, or returns `None` if gitore doesn't know its language.
///
/// `path`: the file's path in the repository's tree
/// `content`: the file's content
pub fn fetch_highlighter_config(
    path: &Path,
    content: &str,
) -> Option<&'static HighlightConfiguration> {
    language_for_file(path, content)
        .map(Language::grammar)
        .map(Grammar::idx)
        .map(|idx| &HIGHLIGHTER_CONFIGS[idx])
}

/// Picks the highlighter for a language token, e.g. the `rust` of a fenced code block, or a
/// language that an injection query asks for. Returns `None` if gitore doesn't know the language.
pub fn fetch_highlighter_config_by_token(token: &str) -> Option<&'static HighlightConfiguration> {
    // As Helix does, try the languages' names before their injection regexes, which 88 of Helix's
    // 332 languages lack (Perl's and Prolog's among them)
    Language::from_name(token)
        .or_else(|| Language::from_injection(token))
        .map(Language::grammar)
        .map(Grammar::idx)
        .map(|idx| &HIGHLIGHTER_CONFIGS[idx])
}

pub struct ComrakHighlightAdapter;

impl SyntaxHighlighterAdapter for ComrakHighlightAdapter {
    fn write_highlighted(
        &self,
        output: &mut dyn fmt::Write,
        highlight: &SyntaxHighlightMeta<'_>,
    ) -> fmt::Result {
        let out = format_file(highlight.code, FileIdentifier::Token(highlight.lang)).map_err(
            |error| {
                // fmt::Error can't carry the error, so log it here.
                error!(?error, "Failed to highlight a code block");
                fmt::Error
            },
        )?;
        output.write_str(&out)
    }

    fn write_pre_tag(
        &self,
        output: &mut dyn fmt::Write,
        _highlight: &SyntaxHighlightMeta<'_>,
        _attributes: BTreeMap<&str, Cow<'_, str>>,
    ) -> fmt::Result {
        output.write_str("<pre>")
    }

    fn write_code_tag(
        &self,
        _output: &mut dyn fmt::Write,
        _highlight: &SyntaxHighlightMeta<'_>,
        _attributes: BTreeMap<&str, Cow<'_, str>>,
    ) -> fmt::Result {
        Ok(())
    }
}

#[derive(Copy, Clone, Debug)]
pub enum FileIdentifier<'a> {
    Path(&'a Path),
    Token(&'a str),
}

fn render_line_prefix(tag: bool, line_number: usize) -> String {
    if !tag {
        return "".to_string();
    }
    format!("<span class='lnb'><a id='n{0}' href='#n{0}'>{0}</a></span><code>", line_number)
}

fn render_line_suffix(tag: bool, line_number: usize) -> String {
    if !tag {
        return "\n".to_string();
    }
    "</code>\n".to_string()
}

pub fn format_file(content: &str, identifier: FileIdentifier<'_>) -> anyhow::Result<String> {
    let config = match identifier {
        FileIdentifier::Path(v) => fetch_highlighter_config(v, content),
        FileIdentifier::Token(v) => fetch_highlighter_config_by_token(v),
    };
    let mut out = String::new();
    format_file_inner(&mut out, content, config, true)?;
    Ok(out)
}

/// Appends `content` to `out` as HTML.
///
/// `config`: the highlighter to use, or `None` to escape `content` as plain text
/// `code_tag`: whether to put each line in a `<code>` after a link to its line number
pub fn format_file_inner(
    out: &mut String,
    content: &str,
    config: Option<&HighlightConfiguration>,
    code_tag: bool,
) -> anyhow::Result<()> {
    let Some(config) = config else {
        for (i, line) in content.lines().enumerate() {
            out.push_str(&render_line_prefix(code_tag, i + 1));
            v_htmlescape::escape_string(line, out);
            out.push_str(&render_line_suffix(code_tag, i + 1));
        }

        return Ok(());
    };

    let mut line_number = 0;
    HIGHLIGHTER.with_borrow_mut(|highlighter| {
        highlighter.parser().reset();

        let spans = highlighter.highlight(config, content.as_bytes(), None, None, |injection| {
            debug!(injection, "Highlighter switch requested");
            fetch_highlighter_config_by_token(injection)
        });

        let mut spans = match spans {
            Ok(v) => v,
            Err(error) => {
                error!(
                    ?error,
                    "Failed to run highlighter, falling back to plaintext"
                );

                for line in content.lines() {
                    line_number = line_number + 1;
                    out.push_str(&render_line_prefix(code_tag, line_number));
                    v_htmlescape::escape_string(line, out);
                    out.push_str(&render_line_suffix(code_tag, line_number));
                }

                return Ok(());
            }
        };

        let mut tag_open = true;
        line_number = line_number + 1;
        out.push_str(&render_line_prefix(code_tag, line_number));

        while let Some(span) = spans.next().transpose()? {
            if !tag_open {
                line_number = line_number + 1;
                out.push_str(&render_line_prefix(code_tag, line_number));
                tag_open = true;
            }

            match span {
                HighlightEvent::Source { start, end } => {
                    let content = &content[start..end];

                    for (i, line) in content.lines().enumerate() {
                        if i != 0 {
                            out.push_str(&render_line_suffix(code_tag, line_number));
                            line_number = line_number + 1;
                            out.push_str(&render_line_prefix(code_tag, line_number));
                        }
                        v_htmlescape::escape_string(line, out);
                    }

                    if content.ends_with('\n') {
                        out.push_str(&render_line_suffix(code_tag, line_number));
                        tag_open = false;
                    }
                }
                HighlightEvent::HighlightStart(highlight) => {
                    write!(
                        out,
                        r#"<span class="highlight {}">"#,
                        HIGHLIGHT_CLASSES[highlight.0]
                    )?;
                }
                HighlightEvent::HighlightEnd => {
                    out.push_str("</span>");
                }
            }
        }

        if tag_open {
            out.push_str(&render_line_suffix(code_tag, line_number));
        }

        Ok::<_, anyhow::Error>(())
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tree_sitter_grammar_repository::Language;

    use super::{FileIdentifier, format_file, language_for_file};

    #[test]
    fn pl_files_are_told_apart_by_content() {
        let language = |path, content| language_for_file(Path::new(path), content);
        let perl = Language::from_name("perl");
        let prolog = Language::from_name("prolog");
        assert!(perl.is_some() && prolog.is_some());

        let prolog_source = ":- module(foo, [bar/1]).\n\nbar(X) :- baz(X).\n";
        let compact_prolog = ":-use_module(library(lists)).\nbar(X):-baz(X).\n";
        let prolog_facts_script = "#!/usr/bin/env swipl\nparent(tom, bob).\n";
        let perl_source = "use strict;\nmy $face = ':-)'; # :- in a comment\n";
        let perl_regex = "return 1 if $v =~ /^(?:-?\\d+)$/;\nprint \"$i:0:-1:0\";\n";
        let perl_script = "#!/usr/bin/env -S perl -w\nfoo(X) :- bar(X);\n";
        assert_eq!(language("lib/foo.pl", prolog_source), prolog);
        assert_eq!(language("lib/foo.pl", compact_prolog), prolog);
        assert_eq!(language("lib/foo.pl", prolog_facts_script), prolog);
        assert_eq!(language("lib/foo.pl", perl_source), perl);
        assert_eq!(language("lib/foo.pl", perl_regex), perl);
        assert_eq!(language("lib/foo.pl", perl_script), perl);
        assert_eq!(language("lib/foo.pl", ""), perl);

        // Other files of either language aren't sniffed
        assert_eq!(language("Foo.pm", prolog_source), perl);
        assert_eq!(language("foo.prolog", perl_source), prolog);
    }

    #[test]
    fn tokens_can_name_a_language() {
        for name in ["perl", "prolog"] {
            let out = format_file("x(1).\n", FileIdentifier::Token(name)).unwrap();
            assert!(out.contains(r#"class="highlight "#), "{name}: {out}");
        }
    }

    #[test]
    fn line_numbers_start_at_one_without_highlighter() {
        let out = format_file(
            "one\ntwo\n",
            FileIdentifier::Path(Path::new("foo.unknown_ext")),
        )
        .unwrap();

        assert!(out.contains(">1<"), "missing line number 1: {out:?}");
        assert!(out.contains(">2<"), "missing line number 2: {out:?}");
        assert!(!out.contains(">0<"), "line number 0 present: {out:?}");
    }
}
