//! A projection of conversation text for a reader that may not see every sender (ADR-0023,
//! slice 7 review 1): a Mobile's `call` results carry first prompts and message previews,
//! which may begin with a sender line naming a Terminal it is not shown. The xshelld call
//! thread sets the projection for the call it runs; the readers here apply it to each text
//! **before** they clip it, so a sender line is never cut in part and then shown. A reader
//! that caches what it read bypasses its cache while a projection is set ([`active`]).

use std::cell::RefCell;

/// Gives the text to show instead, or `None` to keep it.
pub type Projection = Box<dyn Fn(&str) -> Option<String>>;

thread_local! {
    static PROJECTION: RefCell<Option<Projection>> = const { RefCell::new(None) };
}

/// Runs `f` on this thread with `p` applied to the session texts it reads.
pub fn with_text_projection<R>(p: Projection, f: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            PROJECTION.with(|c| c.borrow_mut().take());
        }
    }
    PROJECTION.with(|c| *c.borrow_mut() = Some(p));
    let _reset = Reset;
    f()
}

/// Whether a projection is set on this thread: a cache of what was read must then be
/// neither read nor filled.
pub(crate) fn active() -> bool {
    PROJECTION.with(|c| c.borrow().is_some())
}

/// `s` projected (when a projection is set on this thread), then cut to `max` characters.
pub(crate) fn clip(s: &str, max: usize) -> String {
    let projected = PROJECTION.with(|c| c.borrow().as_ref().and_then(|p| p(s)));
    projected
        .as_deref()
        .unwrap_or(s)
        .chars()
        .take(max)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projected_before_clipping_and_only_inside() {
        let long = format!("SECRET-HEADER{}", "x".repeat(10));
        assert_eq!(clip(&long, 6), "SECRET");
        let got = with_text_projection(
            Box::new(|s: &str| {
                s.strip_prefix("SECRET-HEADER")
                    .map(|r| format!("other:{r}"))
            }),
            || clip(&long, 8),
        );
        assert_eq!(got, "other:xx");
        assert_eq!(clip(&long, 6), "SECRET", "reset after the call");
    }
}
