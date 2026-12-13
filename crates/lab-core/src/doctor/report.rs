//! Turning check results into terminal text, a summary line and an exit code.

use super::{CheckResult, Status};

/// 0 = everything passed, 1 = warnings only, 2 = at least one failure.
pub fn exit_code(results: &[CheckResult]) -> i32 {
    match results.iter().map(|r| r.status).max() {
        Some(Status::Fail) => 2,
        Some(Status::Warn) => 1,
        _ => 0,
    }
}

fn count(results: &[CheckResult], s: Status) -> usize {
    results.iter().filter(|r| r.status == s).count()
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// One line that says how it went and what to do next.
pub fn summary(results: &[CheckResult]) -> String {
    let (p, w, f) = (
        count(results, Status::Pass),
        count(results, Status::Warn),
        count(results, Status::Fail),
    );
    let counts = format!(
        "{} passed, {}, {}",
        p,
        plural(w, "warning", "warnings"),
        plural(f, "failure", "failures")
    );
    match exit_code(results) {
        0 => format!("All {p} checks passed. This host is ready for Testlab."),
        1 => format!("{counts}. Testlab will work; the warnings only limit optional features."),
        _ => format!(
            "{counts}. Fix the ✖ items above (each has a Fix: line), then run `lab-node doctor` again."
        ),
    }
}

pub fn glyph(s: Status) -> &'static str {
    match s {
        Status::Pass => "✔",
        Status::Warn => "▲",
        Status::Fail => "✖",
    }
}

struct Paint(bool);

impl Paint {
    fn wrap(&self, code: &str, s: &str) -> String {
        if self.0 {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_owned()
        }
    }
    fn status(&self, s: Status) -> String {
        let code = match s {
            Status::Pass => "32",
            Status::Warn => "33",
            Status::Fail => "31",
        };
        self.wrap(code, glyph(s))
    }
}

/// The human report: one line per check, `Fix:` lines under warnings and failures, then
/// the summary. `color` adds ANSI colors (only when writing to a terminal).
pub fn render_text(results: &[CheckResult], color: bool) -> String {
    let paint = Paint(color);
    let width = results
        .iter()
        .map(|r| r.title.chars().count())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for r in results {
        let pad = " ".repeat(width - r.title.chars().count());
        let _ = std::fmt::Write::write_fmt(
            &mut out,
            format_args!(
                "{} {}{pad}  {}\n",
                paint.status(r.status),
                paint.wrap("1", &r.title),
                r.detail
            ),
        );
        if let Some(fix) = &r.fix {
            let indent = " ".repeat(width + 4);
            let _ = std::fmt::Write::write_fmt(
                &mut out,
                format_args!("{indent}{} {fix}\n", paint.wrap("1;36", "Fix:")),
            );
        }
    }
    out.push('\n');
    out.push_str(&summary(results));
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(id: &str, status: Status, fix: Option<&str>) -> CheckResult {
        CheckResult {
            id: id.into(),
            title: id.to_uppercase(),
            status,
            detail: format!("{id} detail"),
            fix: fix.map(Into::into),
        }
    }

    #[test]
    fn exit_codes() {
        assert_eq!(exit_code(&[]), 0);
        assert_eq!(exit_code(&[r("a", Status::Pass, None)]), 0);
        assert_eq!(
            exit_code(&[r("a", Status::Pass, None), r("b", Status::Warn, Some("x"))]),
            1
        );
        assert_eq!(
            exit_code(&[
                r("a", Status::Fail, Some("x")),
                r("b", Status::Warn, Some("y"))
            ]),
            2
        );
    }

    #[test]
    fn summaries() {
        assert_eq!(
            summary(&[r("a", Status::Pass, None), r("b", Status::Pass, None)]),
            "All 2 checks passed. This host is ready for Testlab."
        );
        assert_eq!(
            summary(&[r("a", Status::Pass, None), r("b", Status::Warn, Some("x"))]),
            "1 passed, 1 warning, 0 failures. Testlab will work; the warnings only limit optional features."
        );
        assert!(
            summary(&[
                r("a", Status::Fail, Some("x")),
                r("b", Status::Fail, Some("x"))
            ])
            .starts_with("0 passed, 0 warnings, 2 failures. Fix the ✖ items")
        );
    }

    #[test]
    fn text_layout() {
        let text = render_text(
            &[
                r("cpu", Status::Pass, None),
                r("memory", Status::Warn, Some("add RAM")),
            ],
            false,
        );
        let expected = "\
✔ CPU     cpu detail
▲ MEMORY  memory detail
          Fix: add RAM

1 passed, 1 warning, 0 failures. Testlab will work; the warnings only limit optional features.
";
        assert_eq!(text, expected);
        // Colors only when asked.
        assert!(!text.contains('\x1b'));
        assert!(render_text(&[r("cpu", Status::Pass, None)], true).contains("\x1b[32m✔"));
    }

    #[test]
    fn json_schema_is_stable() {
        let v = serde_json::to_value([
            r("kvm", Status::Pass, None),
            r("memory", Status::Warn, Some("add RAM")),
        ])
        .unwrap();
        assert_eq!(
            v,
            serde_json::json!([
                {"id": "kvm", "title": "KVM", "status": "pass", "detail": "kvm detail", "fix": null},
                {"id": "memory", "title": "MEMORY", "status": "warn", "detail": "memory detail", "fix": "add RAM"}
            ])
        );
    }
}
