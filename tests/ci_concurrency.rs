//! CI keeps one run of each head of a pull request, and ends no other run (#123).
//!
//! A push that moves a pull request's head and its base branch starts two full
//! runs of one commit. `ci.yml`'s concurrency group ends the older one. A group
//! that is too wide does harm: it ends the red run of the commit before, or a
//! merge queue's run, or replaces one that still waits, because GitHub keeps
//! one waiting run per group. So these checks evaluate the two expressions for
//! pairs of runs, rather than compare their text.

use std::fs;
use std::path::PathBuf;

fn read(rel: &str) -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()))
}

/// What a workflow expression can read of one run.
#[derive(Clone, Copy)]
struct Run {
    event: &'static str,
    /// The pull request's number and head commit.
    pull: Option<(&'static str, &'static str)>,
    git_ref: &'static str,
    sha: &'static str,
    id: &'static str,
}

const fn pull(number: &'static str, head: &'static str, id: &'static str) -> Run {
    Run {
        event: "pull_request",
        pull: Some((number, head)),
        git_ref: "refs/pull/merge",
        sha: "merge-commit",
        id,
    }
}

const fn other(
    event: &'static str,
    git_ref: &'static str,
    sha: &'static str,
    id: &'static str,
) -> Run {
    Run {
        event,
        pull: None,
        git_ref,
        sha,
        id,
    }
}

const MAIN: &str = "refs/heads/main";
const QUEUE: &str = "refs/heads/gh-readonly-queue/main/pr-7";

/// Runs that decide or record what is on `main`: two of one commit included.
const PROTECTED: [Run; 6] = [
    other("push", MAIN, "aaa", "1"),
    other("push", MAIN, "aaa", "2"),
    other("push", MAIN, "bbb", "3"),
    other("merge_group", QUEUE, "aaa", "4"),
    other("merge_group", QUEUE, "aaa", "5"),
    other("merge_group", QUEUE, "bbb", "6"),
];

#[derive(Clone, Debug, PartialEq)]
enum Value {
    Null,
    Bool(bool),
    Text(String),
}

impl Value {
    fn truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Text(t) => !t.is_empty(),
        }
    }

    fn text(&self) -> String {
        match self {
            Value::Null => String::new(),
            Value::Bool(b) => b.to_string(),
            Value::Text(t) => t.clone(),
        }
    }
}

/// The part of GitHub's expression language a concurrency setting needs.
/// Anything else panics: a guess here would be a check that cannot fail.
struct Parser<'a> {
    rest: &'a str,
    run: Run,
}

impl Parser<'_> {
    fn eat(&mut self, token: &str) -> bool {
        self.rest = self.rest.trim_start();
        match self.rest.strip_prefix(token) {
            Some(rest) => {
                self.rest = rest;
                true
            }
            None => false,
        }
    }

    fn or(&mut self) -> Value {
        let mut left = self.and();
        while self.eat("||") {
            let right = self.and();
            left = if left.truthy() { left } else { right };
        }
        left
    }

    fn and(&mut self) -> Value {
        let mut left = self.equality();
        while self.eat("&&") {
            let right = self.equality();
            left = if left.truthy() { right } else { left };
        }
        left
    }

    fn equality(&mut self) -> Value {
        let left = self.unary();
        if self.eat("==") {
            Value::Bool(left == self.unary())
        } else if self.eat("!=") {
            Value::Bool(left != self.unary())
        } else {
            left
        }
    }

    fn unary(&mut self) -> Value {
        if self.eat("!") {
            return Value::Bool(!self.unary().truthy());
        }
        if self.eat("(") {
            let value = self.or();
            assert!(self.eat(")"), "no `)` before `{}`", self.rest);
            return value;
        }
        if self.eat("'") {
            let end = self.rest.find('\'').expect("a closed string");
            let text = self.rest[..end].to_string();
            self.rest = &self.rest[end + 1..];
            return Value::Text(text);
        }
        let end = self
            .rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || "._-".contains(c)))
            .unwrap_or(self.rest.len());
        let name = &self.rest[..end];
        self.rest = &self.rest[end..];
        if self.eat("(") {
            let mut args = vec![self.or()];
            while self.eat(",") {
                args.push(self.or());
            }
            assert!(self.eat(")"), "no `)` before `{}`", self.rest);
            return call(name, &args);
        }
        self.name(name)
    }

    fn name(&self, name: &str) -> Value {
        let text = |t: &str| Value::Text(t.to_string());
        match name {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            "github.workflow" => text("CI"),
            "github.event_name" => text(self.run.event),
            "github.ref" => text(self.run.git_ref),
            "github.sha" => text(self.run.sha),
            "github.run_id" => text(self.run.id),
            "github.event.pull_request.number" => {
                self.run.pull.map_or(Value::Null, |(n, _)| text(n))
            }
            "github.event.pull_request.head.sha" => {
                self.run.pull.map_or(Value::Null, |(_, h)| text(h))
            }
            _ => panic!("this guard does not know `{name}`: teach it, with the value GitHub gives"),
        }
    }
}

fn call(name: &str, args: &[Value]) -> Value {
    match name {
        "format" => {
            let mut out = args[0].text();
            for (i, arg) in args[1..].iter().enumerate() {
                out = out.replace(&format!("{{{i}}}"), &arg.text());
            }
            Value::Text(out)
        }
        "startsWith" => Value::Bool(args[0].text().starts_with(&args[1].text())),
        _ => panic!("this guard does not know the function `{name}`"),
    }
}

/// `template` with each `${{ }}` replaced by its value for `run`.
fn evaluate(template: &str, run: Run) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("${{") {
        let end = start + rest[start..].find("}}").expect("a closed `${{`");
        out.push_str(&rest[..start]);
        let mut parser = Parser {
            rest: &rest[start + 3..end],
            run,
        };
        out.push_str(&parser.or().text());
        assert!(
            parser.rest.trim().is_empty(),
            "not understood: `{}`",
            parser.rest
        );
        rest = &rest[end + 2..];
    }
    out + rest
}

/// The `group` and `cancel-in-progress` of a workflow's own concurrency block.
fn concurrency(workflow: &str) -> Option<(String, String)> {
    let block: Vec<&str> = workflow
        .lines()
        .skip_while(|l| l.trim_end() != "concurrency:")
        .skip(1)
        .take_while(|l| l.is_empty() || l.starts_with(' ') || l.starts_with('#'))
        .collect();
    let value = |key: &str| {
        block
            .iter()
            .find_map(|l| l.trim().strip_prefix(key))
            .map(|v| v.trim().to_string())
    };
    Some((value("group:")?, value("cancel-in-progress:")?))
}

/// Every rule that `group` and `cancel` break.
fn broken_rules(group: &str, cancel: &str) -> Vec<String> {
    let group_of = |run| evaluate(group, run);
    let cancels = |run| evaluate(cancel, run) == "true";
    let mut broken = Vec::new();

    let (first, second) = (pull("7", "aaa", "10"), pull("7", "aaa", "11"));
    if group_of(first) != group_of(second) || !cancels(second) {
        broken.push("two runs of one pull request's head both go on to the end".to_string());
    }
    if group_of(first) == group_of(pull("7", "bbb", "12")) {
        broken.push("a push ends the run of the head before it, a red one included".to_string());
    }
    if group_of(first) == group_of(pull("8", "aaa", "13")) {
        broken.push("two pull requests with one head share a group".to_string());
    }
    for (i, run) in PROTECTED.iter().enumerate() {
        let name = format!("{} run {}", run.event, run.id);
        if cancels(*run) {
            broken.push(format!("a {name} cancels what is in its group"));
        }
        if group_of(*run) == group_of(first) {
            broken.push(format!("a {name} shares a group with a pull request's run"));
        }
        for later in &PROTECTED[i + 1..] {
            if group_of(*run) == group_of(*later) {
                broken.push(format!(
                    "a {name} shares a group with {} run {}, so one waits and can be replaced",
                    later.event, later.id
                ));
            }
        }
    }
    broken
}

#[test]
fn ci_keeps_one_run_per_pull_request_head_and_ends_no_other() {
    let (group, cancel) = concurrency(&read(".github/workflows/ci.yml")).expect(
        "ci.yml has no concurrency group with cancel-in-progress, so a push that moves a pull \
         request's head and its base leaves two full runs of one commit",
    );
    let broken = broken_rules(&group, &cancel);
    assert!(broken.is_empty(), "ci.yml:\n  {}", broken.join("\n  "));
}

/// A job's own group could end, or replace, a job of a run the workflow's
/// group protects.
#[test]
fn no_job_of_ci_has_a_concurrency_group_of_its_own() {
    for file in ["ci.yml", "matrix.yml"] {
        let workflow = read(&format!(".github/workflows/{file}"));
        let nested = workflow
            .lines()
            .find(|l| l.starts_with(' ') && l.trim_start().starts_with("concurrency:"));
        assert_eq!(nested, None, "{file} has a job with a concurrency group");
    }
}

/// The rules above refuse the settings that look right and are not.
#[test]
fn a_group_that_is_too_wide_or_too_narrow_is_refused() {
    let on_pull = "${{ github.event_name == 'pull_request' }}";
    for (group, cancel, rule) in [
        (
            "ci-${{ github.event.pull_request.number || github.run_id }}",
            on_pull,
            "a push ends the run of the head before it",
        ),
        (
            "ci-${{ github.event.pull_request.head.sha || github.run_id }}",
            on_pull,
            "two pull requests with one head share a group",
        ),
        (
            "ci-${{ github.event.pull_request.number }}-${{ github.event.pull_request.head.sha || github.sha }}",
            on_pull,
            "so one waits and can be replaced",
        ),
        (
            "ci-${{ github.event.pull_request.number }}-${{ github.event.pull_request.head.sha || github.run_id }}",
            "true",
            "cancels what is in its group",
        ),
        (
            "ci-${{ github.event.pull_request.number }}-${{ github.event.pull_request.head.sha || github.run_id }}",
            "false",
            "both go on to the end",
        ),
        ("ci-${{ github.run_id }}", on_pull, "both go on to the end"),
    ] {
        let broken = broken_rules(group, cancel);
        assert!(
            broken.iter().any(|b| b.contains(rule)),
            "`{group}` with `{cancel}` is not refused for: {rule}\n  {}",
            broken.join("\n  ")
        );
    }
}
