//! Splits shell code into simple commands, each a list of words with source spans.
//!
//! This is not a shell parser. It finds the commands a reader would run from the repository root
//! and gives up on anything it cannot follow: after a `cd`, the rest of a block runs elsewhere.

use std::ops::Range;

use crate::markdown::{CodeBlock, CodeLine, InlineCode};
use crate::types::SourceSpan;

/// Info-string languages whose blocks hold shell commands.
const SHELL_LANGS: [&str; 6] = ["sh", "bash", "zsh", "shell", "console", "shellsession"];

/// Languages whose lines are output unless they start with a prompt.
const SESSION_LANGS: [&str; 2] = ["console", "shellsession"];

const PROMPT: &str = "$ ";

/// Words that run the command after them.
const WRAPPERS: [&str; 6] = ["env", "sudo", "time", "exec", "npx", "nohup"];

/// Shell keywords that may precede a command.
const KEYWORDS: [&str; 8] = ["if", "then", "else", "elif", "do", "while", "until", "!"];

/// One word of a command, with quotes kept as written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    pub text: String,
    pub span: SourceSpan,
}

/// The simple commands in a fenced shell code block that run from the repository root.
pub fn block_commands(block: &CodeBlock) -> Vec<Vec<Word>> {
    let Some(lang) = block
        .lang
        .as_deref()
        .filter(|lang| SHELL_LANGS.contains(lang))
    else {
        return Vec::new();
    };
    let prompted = block
        .lines
        .iter()
        .any(|line| line.text.trim_start().starts_with(PROMPT));
    if !prompted && SESSION_LANGS.contains(&lang) {
        return Vec::new();
    }

    let mut commands = Vec::new();
    let mut heredoc: Option<String> = None;
    let mut pending: Vec<Token> = Vec::new();
    for line in &block.lines {
        if let Some(delimiter) = &heredoc {
            if line.text.trim() == delimiter {
                heredoc = None;
            }
            continue;
        }
        let continuing = !pending.is_empty();
        let Some(mut range) = command_range(line, prompted, continuing) else {
            continue;
        };
        let continues = ends_with_line_continuation(&line.text[range.clone()]);
        if continues {
            range.end = line.text[..range.end].trim_end().len() - 1;
        }
        tokenize(line, range, &mut pending);
        if continues {
            continue;
        }
        let tokens = std::mem::take(&mut pending);
        heredoc = heredoc_delimiter(&tokens);
        let (line_commands, changes_dir) = split_commands(tokens);
        commands.extend(line_commands);
        if changes_dir {
            break;
        }
    }
    commands
}

/// The command in an inline code span such as `` `npm run build` ``, when it is exactly one
/// simple command. Every word gets the span of the whole code span.
pub fn inline_command(code: &InlineCode) -> Option<Vec<Word>> {
    let text = code.text.trim();
    let text = text.strip_prefix(PROMPT).unwrap_or(text);
    let line = CodeLine {
        text: text.to_owned(),
        span: code.span,
    };
    let mut tokens = Vec::new();
    tokenize(&line, 0..text.len(), &mut tokens);
    let words = tokens
        .into_iter()
        .map(|token| match token {
            Token::Word(word) => Some(Word {
                span: code.span,
                ..word
            }),
            Token::Operator | Token::Comment => None,
        })
        .collect::<Option<Vec<_>>>()?;
    (!words.is_empty()).then_some(words)
}

/// The part of `line` that holds a command, or `None` for output and comment-only lines.
fn command_range(line: &CodeLine, prompted: bool, continuing: bool) -> Option<Range<usize>> {
    let text = &line.text;
    let indent = text.len() - text.trim_start().len();
    let start = if continuing {
        // A console continuation line may start with the `> ` secondary prompt.
        let rest = &text[indent..];
        indent
            + if prompted && rest.starts_with("> ") {
                2
            } else {
                0
            }
    } else if prompted {
        let rest = text[indent..].strip_prefix(PROMPT)?;
        text.len() - rest.len()
    } else {
        indent
    };
    Some(start..text.len())
}

/// Whether `text` ends with an unescaped `\`.
fn ends_with_line_continuation(text: &str) -> bool {
    let text = text.trim_end();
    (text.len() - text.trim_end_matches('\\').len()) % 2 == 1
}

#[derive(Debug)]
enum Token {
    Word(Word),
    /// `&&`, `||`, `;`, `|`, `&`, `(`, or `)`.
    Operator,
    /// A `#` comment, which ends the line.
    Comment,
}

/// Appends the tokens in `line.text[range]`.
fn tokenize(line: &CodeLine, range: Range<usize>, tokens: &mut Vec<Token>) {
    let text = &line.text[..range.end];
    let mut chars = text[range.start..]
        .char_indices()
        .map(|(at, c)| (at + range.start, c))
        .peekable();
    while let Some(&(start, c)) = chars.peek() {
        match c {
            _ if c.is_whitespace() => {
                chars.next();
            }
            '#' => {
                tokens.push(Token::Comment);
                return;
            }
            ';' | '|' | '(' | ')' => {
                chars.next();
                chars.next_if(|&(_, next)| next == c || (c == '|' && next == '&'));
                tokens.push(Token::Operator);
            }
            '&' if !text[start..].starts_with("&>") => {
                chars.next();
                chars.next_if(|&(_, next)| next == '&');
                tokens.push(Token::Operator);
            }
            _ => {
                let end = word_end(text, &mut chars);
                tokens.push(Token::Word(Word {
                    text: text[start..end].to_owned(),
                    span: line.subspan(start..end),
                }));
            }
        }
    }
}

/// Consumes one word, keeping quoted text and escapes together, and returns its end offset.
fn word_end(
    text: &str,
    chars: &mut std::iter::Peekable<impl Iterator<Item = (usize, char)>>,
) -> usize {
    let mut quote: Option<char> = None;
    let mut previous = ' ';
    while let Some(&(at, c)) = chars.peek() {
        match quote {
            Some(open) if c == open => quote = None,
            Some('"') if c == '\\' => {
                chars.next();
            }
            Some(_) => {}
            None => match c {
                '\'' | '"' => quote = Some(c),
                '\\' => {
                    chars.next();
                }
                ';' | '|' | '(' | ')' => return at,
                '&' if previous != '<' && previous != '>' && !text[at..].starts_with("&>") => {
                    return at;
                }
                _ if c.is_whitespace() => return at,
                _ => {}
            },
        }
        previous = c;
        chars.next();
    }
    text.len()
}

/// The delimiter of a heredoc that starts on this line, such as `EOF` in `cat <<'EOF'`.
fn heredoc_delimiter(tokens: &[Token]) -> Option<String> {
    let mut words = tokens.iter().filter_map(|token| match token {
        Token::Word(word) => Some(word.text.as_str()),
        Token::Operator | Token::Comment => None,
    });
    while let Some(word) = words.next() {
        let Some(rest) = word.strip_prefix("<<") else {
            continue;
        };
        if rest.starts_with('<') {
            continue;
        }
        let rest = rest.strip_prefix('-').unwrap_or(rest);
        let delimiter = if rest.is_empty() { words.next()? } else { rest };
        return Some(delimiter.trim_matches(['\'', '"']).to_owned());
    }
    None
}

/// Splits a logical line into simple commands with wrappers, assignments, and redirections
/// removed. Stops at a `cd`, `pushd`, or `popd` and reports it, because later commands run
/// in another directory.
fn split_commands(tokens: Vec<Token>) -> (Vec<Vec<Word>>, bool) {
    let mut commands = Vec::new();
    let mut current = Vec::new();
    for token in tokens.into_iter().chain([Token::Operator]) {
        match token {
            Token::Word(word) => current.push(word),
            Token::Operator | Token::Comment => {
                let words = simple_command(std::mem::take(&mut current));
                if words
                    .first()
                    .is_some_and(|word| matches!(word.text.as_str(), "cd" | "pushd" | "popd"))
                {
                    return (commands, true);
                }
                if !words.is_empty() {
                    commands.push(words);
                }
            }
        }
    }
    (commands, false)
}

/// Drops redirections, then leading keywords, variable assignments, and wrapper commands with
/// their flags.
fn simple_command(words: Vec<Word>) -> Vec<Word> {
    let mut kept = Vec::new();
    let mut skip_next = false;
    for word in words {
        if std::mem::take(&mut skip_next) {
            continue;
        }
        if is_redirection(&word.text) {
            skip_next = word.text.ends_with(['<', '>']);
            continue;
        }
        kept.push(word);
    }
    let start = kept
        .iter()
        .position(|word| {
            let text = word.text.as_str();
            !(KEYWORDS.contains(&text)
                || WRAPPERS.contains(&text)
                || is_assignment(text)
                || text.starts_with('-'))
        })
        .unwrap_or(kept.len());
    // A flag before the command belongs to a wrapper; without one, the "command" is a flag.
    if kept[..start].iter().any(|word| word.text.starts_with('-'))
        && !kept[..start]
            .iter()
            .any(|word| WRAPPERS.contains(&word.text.as_str()))
    {
        return Vec::new();
    }
    kept.split_off(start)
}

/// `>out`, `2>&1`, `<in`, or `<<EOF`, outside quotes.
fn is_redirection(word: &str) -> bool {
    let unquoted = word.split(['\'', '"']).next().unwrap_or_default();
    unquoted.contains(['<', '>'])
}

/// `NAME=value`.
pub fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::parse_markdown;
    use crate::types::RepoPath;

    /// The commands in the first code block of `source`, as word texts.
    fn commands(source: &str) -> Vec<Vec<String>> {
        let doc = parse_markdown(RepoPath::parse("doc.md").unwrap(), source);
        let block = &doc.code_blocks[0];
        let commands = block_commands(block);
        for word in commands.iter().flatten() {
            assert_eq!(&source[word.span.byte_start..word.span.byte_end], word.text);
        }
        commands
            .into_iter()
            .map(|words| words.into_iter().map(|word| word.text).collect())
            .collect()
    }

    fn texts(lines: &[&[&str]]) -> Vec<Vec<String>> {
        lines
            .iter()
            .map(|words| words.iter().map(|word| (*word).to_owned()).collect())
            .collect()
    }

    #[test]
    fn shell_blocks_split_compound_lines() {
        let source = "```bash\nnpm install && npm run build; make test || true\n\
                      cat file | just lint & cargo run --bin x\n```\n";
        assert_eq!(
            commands(source),
            texts(&[
                &["npm", "install"],
                &["npm", "run", "build"],
                &["make", "test"],
                &["true"],
                &["cat", "file"],
                &["just", "lint"],
                &["cargo", "run", "--bin", "x"],
            ])
        );
    }

    #[test]
    fn only_shell_languages_are_read() {
        for lang in ["", "js", "text", "powershell", "{.sh}"] {
            let source = format!("```{lang}\nnpm run build\n```\n");
            assert_eq!(commands(&source), texts(&[]), "{lang}");
        }
        for lang in ["sh", "Shell", "zsh", "bash"] {
            let source = format!("```{lang}\nnpm run build\n```\n");
            assert_eq!(commands(&source).len(), 1, "{lang}");
        }
    }

    #[test]
    fn prompts_mark_commands_and_other_lines_are_output() {
        let source = "```sh\n$ npm run build\nnpm run not-a-command\n  $ make test\n$\n```\n";
        assert_eq!(
            commands(source),
            texts(&[&["npm", "run", "build"], &["make", "test"]])
        );
        let console = "```console\nmake: *** No rule to make target\nnpm run output\n```\n";
        assert_eq!(commands(console), texts(&[]));
    }

    #[test]
    fn comments_heredocs_and_continuations() {
        let source = "```sh\n# make commented\nmake a # make b\ncat <<'EOF' > out.txt\n\
                      make in-heredoc\nEOF\ncat <<-END\n\tnpm run x\n\tEND\n\
                      cargo run \\\n  --bin tool \\\n  -- --bin other\njust c\n```\n";
        assert_eq!(
            commands(source),
            texts(&[
                &["make", "a"],
                &["cat"],
                &["cat"],
                &["cargo", "run", "--bin", "tool", "--", "--bin", "other"],
                &["just", "c"],
            ])
        );
    }

    #[test]
    fn console_continuations_drop_the_secondary_prompt() {
        let source = "```console\n$ make \\\n> release\noutput\n```\n";
        assert_eq!(commands(source), texts(&[&["make", "release"]]));
    }

    #[test]
    fn changing_directory_ends_the_block() {
        let source = "```sh\nnpm run a && cd web && npm run b\nnpm run c\n```\n";
        assert_eq!(commands(source), texts(&[&["npm", "run", "a"]]));
        let source = "```sh\n(cd web && make b)\nmake c\n```\n";
        assert_eq!(commands(source), texts(&[]));
        let source = "```sh\npushd web\nmake c\n```\n";
        assert_eq!(commands(source), texts(&[]));
    }

    #[test]
    fn wrappers_assignments_and_redirections_are_removed() {
        let source = "```sh\nFOO=1 BAR=\"a b\" make test\nsudo -E env X=1 make install\n\
                      time npm run build > log.txt 2>&1\nmake check 2> err.txt\n\
                      if make lint; then echo ok; fi\nnpx just fmt\n-x make\n```\n";
        assert_eq!(
            commands(source),
            texts(&[
                &["make", "test"],
                &["make", "install"],
                &["npm", "run", "build"],
                &["make", "check"],
                &["make", "lint"],
                &["echo", "ok"],
                &["fi"],
                &["just", "fmt"],
            ])
        );
    }

    #[test]
    fn quotes_keep_operators_inside_words() {
        let source = "```sh\necho \"npm run a && make b\" 'x;y' && make \"c d\"\n```\n";
        assert_eq!(
            commands(source),
            texts(&[
                &["echo", "\"npm run a && make b\"", "'x;y'"],
                &["make", "\"c d\""],
            ])
        );
    }

    #[test]
    fn inline_commands_are_single_simple_commands() {
        let doc = parse_markdown(
            RepoPath::parse("doc.md").unwrap(),
            "`npm run build` `$ make test` `make a && make b` `make # x` ``\n",
        );
        let commands: Vec<_> = doc
            .inline_codes
            .iter()
            .map(|code| {
                inline_command(code)
                    .map(|words| words.into_iter().map(|w| w.text).collect::<Vec<_>>())
            })
            .collect();
        assert_eq!(
            commands,
            [
                Some(vec!["npm".to_owned(), "run".to_owned(), "build".to_owned()]),
                Some(vec!["make".to_owned(), "test".to_owned()]),
                None,
                None,
            ]
        );
    }
}
