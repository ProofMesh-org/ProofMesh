#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InterpState {
    None,
    /// Next `"` (after optional whitespace/comments) opens a strict,
    /// non-backtracking interpolated string (`s!`, `f!` not preceded by `.`).
    StrictReady,
    /// Next `"` opens an ambiguous / backtracking-choice interpolated string
    /// (`m!`, `v!`, `dbg_trace`, `println!`, `trace[...]`, `trace_goal[...]`,
    /// `throwError*`, `logNamed*`, `report*Issue!`). Any unescaped `{` fails closed.
    AmbiguousReady,
    /// Saw `trace` / `Macro.trace` / `trace_goal`; waiting for `[` before `]`.
    ExpectTraceBracket,
    /// Inside `[...]` after `trace` / `Macro.trace` / `trace_goal`.
    InTraceBracket {
        depth: usize,
    },
    /// Waiting for `remaining` atomic arguments before an interpolated string
    /// (for `throwErrorAt`, `throwNamedError*`, `logNamed*`).
    PendingArgs {
        remaining: u8,
        in_dotted_ident: bool,
    },
    /// Inside a balanced `(...)` / `[...]` argument of `PendingArgs`.
    InArgGroup {
        remaining: u8,
        open: char,
        close: char,
        depth: usize,
    },
}

pub(super) fn interp_state_for_ident(ident: &str, preceded_by_dot: bool) -> InterpState {
    match ident {
        // `s!` and `f!` are non-backtracking interpolated-string keywords in `Init`,
        // EXCEPT when field/namespace-qualified (`Foo.s! "..."`), where Lean parses
        // a normal function application with a plain string literal.
        "s!" | "f!" => {
            if preceded_by_dot {
                InterpState::None
            } else {
                InterpState::StrictReady
            }
        }
        // Backtracking-choice (`interpolatedStr <|> term`) or import-dependent
        // macros (`m!`, `v!`, `dbg_trace`, `println!`, `throwError*`, `report*Issue!`):
        // fail closed if `{` appears inside the string literal so Lean 4 cannot
        // backtrack to a plain string while our lexer enters `InterpExpr`.
        "m!" | "v!" | "println!" | "dbg_trace" | "throwError" | "reportIssue!"
        | "reportDbgIssue!" | "reportEMatchIssue!" => InterpState::AmbiguousReady,
        "trace" | "trace_goal" => InterpState::ExpectTraceBracket,
        "throwErrorAt" | "throwNamedError" | "logNamedError" | "logNamedWarning" => {
            InterpState::PendingArgs {
                remaining: 1,
                in_dotted_ident: false,
            }
        }
        "throwNamedErrorAt" | "logNamedErrorAt" | "logNamedWarningAt" => InterpState::PendingArgs {
            remaining: 2,
            in_dotted_ident: false,
        },
        _ => InterpState::None,
    }
}

pub(super) fn finish_pending_arg(remaining: u8) -> InterpState {
    if remaining <= 1 {
        InterpState::AmbiguousReady
    } else {
        InterpState::PendingArgs {
            remaining: remaining - 1,
            in_dotted_ident: false,
        }
    }
}

pub(super) fn interp_state_after_symbol(interp_state: InterpState, ch: char) -> InterpState {
    match interp_state {
        InterpState::ExpectTraceBracket if ch == '[' => InterpState::InTraceBracket { depth: 1 },
        InterpState::InTraceBracket { depth } if ch == '[' => {
            InterpState::InTraceBracket { depth: depth + 1 }
        }
        InterpState::InTraceBracket { depth } if ch == ']' => {
            if depth <= 1 {
                InterpState::AmbiguousReady
            } else {
                InterpState::InTraceBracket { depth: depth - 1 }
            }
        }
        InterpState::InTraceBracket { .. } => interp_state,
        InterpState::PendingArgs {
            remaining,
            in_dotted_ident: true,
        } if ch == '.' => InterpState::PendingArgs {
            remaining,
            in_dotted_ident: true,
        },
        InterpState::PendingArgs {
            remaining,
            in_dotted_ident: false,
        } if matches!(ch, '(' | '[') => InterpState::InArgGroup {
            remaining,
            open: ch,
            close: if ch == '(' { ')' } else { ']' },
            depth: 1,
        },
        InterpState::PendingArgs {
            remaining,
            in_dotted_ident: true,
        } if ch == '[' => InterpState::InArgGroup {
            remaining,
            open: '[',
            close: ']',
            depth: 1,
        },
        InterpState::InArgGroup {
            remaining,
            open,
            close,
            depth,
        } if ch == open => InterpState::InArgGroup {
            remaining,
            open,
            close,
            depth: depth + 1,
        },
        InterpState::InArgGroup {
            remaining,
            open,
            close,
            depth,
        } if ch == close => {
            if depth <= 1 {
                finish_pending_arg(remaining)
            } else {
                InterpState::InArgGroup {
                    remaining,
                    open,
                    close,
                    depth: depth - 1,
                }
            }
        }
        InterpState::InArgGroup { .. } => interp_state,
        _ => InterpState::None,
    }
}
