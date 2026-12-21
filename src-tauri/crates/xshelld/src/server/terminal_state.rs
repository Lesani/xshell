//! Owned by TermOutput. No callback from the observer into the PTY or the Daemon.
#[cfg(not(feature = "ghostty-vt"))]
mod engine {
    use xshell_core::terminal::replay::ReplayBuffer;
    pub(super) struct State(pub ReplayBuffer);
    impl State {
        pub fn new(_: u16, _: u16, capacity: usize) -> Result<Self, String> {
            Ok(Self(ReplayBuffer::new(capacity)))
        }
        pub fn resize(&mut self, _: u16, _: u16) -> Result<(), String> {
            Ok(())
        }
        pub fn push(&mut self, bytes: &[u8]) {
            self.0.push(bytes);
        }
        pub fn bracketed_paste(&self) -> bool {
            self.0.bracketed_paste()
        }
        pub fn render(&self, limit: usize) -> Vec<u8> {
            self.0.snapshot_tail(limit)
        }
    }
}

#[cfg(feature = "ghostty-vt")]
mod engine {
    use std::{ffi::c_void, ptr::NonNull};
    type Handle = *mut c_void;
    unsafe extern "C" {
        fn xs_vt_new(cols: u16, rows: u16, history: usize) -> Handle;
        fn xs_vt_paste(t: Handle) -> bool;
        fn xs_vt_snapshot(
            t: Handle,
            buf: *mut u8,
            cap: usize,
            scratch: *mut u8,
            scratch_cap: usize,
            visible_only: bool,
        ) -> usize;
        fn ghostty_terminal_free(t: Handle);
        fn ghostty_terminal_resize(t: Handle, cols: u16, rows: u16, width: u32, height: u32)
            -> i32;
        fn ghostty_terminal_vt_write(t: Handle, bytes: *const u8, len: usize);
    }

    pub(super) struct State(NonNull<c_void>);
    // SAFETY: single owner, no callbacks or thread-affine allocator. TermOutput's
    // mutex serializes all access, including projection. State is not Sync.
    unsafe impl Send for State {}
    impl Drop for State {
        fn drop(&mut self) {
            // SAFETY: unique handle from xs_vt_new; released exactly once.
            unsafe { ghostty_terminal_free(self.0.as_ptr()) }
        }
    }
    impl State {
        pub fn new(cols: u16, rows: u16, history: usize) -> Result<Self, String> {
            // SAFETY: by-value arguments, null signals allocation/configuration failure.
            NonNull::new(unsafe { xs_vt_new(cols, rows, history) })
                .map(Self)
                .ok_or_else(|| "cannot initialize Terminal state".to_owned())
        }
        pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), String> {
            // SAFETY: the live handle is exclusively borrowed for the call.
            match unsafe { ghostty_terminal_resize(self.0.as_ptr(), cols, rows, 0, 0) } {
                0 => Ok(()),
                _ => Err("cannot resize Terminal state".into()),
            }
        }
        pub fn push(&mut self, bytes: &[u8]) {
            // SAFETY: synchronous write, no retained references to the slice.
            unsafe { ghostty_terminal_vt_write(self.0.as_ptr(), bytes.as_ptr(), bytes.len()) }
        }
        pub fn bracketed_paste(&self) -> bool {
            // SAFETY: handle is live and no concurrent calls are possible.
            unsafe { xs_vt_paste(self.0.as_ptr()) }
        }
        pub fn render(&self, limit: usize) -> Vec<u8> {
            let mut out = Vec::with_capacity(limit.min(4 * 1024 * 1024));
            let mut scratch = Vec::with_capacity(16 * 1024 * 1024);
            for visible_only in [false, true] {
                // SAFETY: append checks each write against the matching capacity.
                // Neither allocation escapes; zero means discard the entire attempt.
                let n = unsafe {
                    xs_vt_snapshot(
                        self.0.as_ptr(),
                        out.as_mut_ptr(),
                        out.capacity(),
                        scratch.as_mut_ptr(),
                        scratch.capacity(),
                        visible_only,
                    )
                };
                if n != 0 {
                    assert!(n <= out.capacity());
                    // SAFETY: the adapter initialized exactly this prefix.
                    unsafe { out.set_len(n) };
                    break;
                }
            }
            out
        }
    }
}

/// Restored records without a live process have no screen to allocate.
#[derive(Default)]
pub(super) struct TerminalState {
    engine: Option<engine::State>,
    invalid: bool,
}
impl TerminalState {
    pub fn new(cols: u16, rows: u16, capacity: usize) -> Result<Self, String> {
        engine::State::new(cols, rows, capacity).map(|state| Self {
            engine: Some(state),
            invalid: false,
        })
    }
    pub fn push(&mut self, bytes: &[u8]) {
        if let Some(state) = &mut self.engine {
            state.push(bytes);
        }
    }
    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), String> {
        if let Some(state) = &mut self.engine {
            if let Err(e) = state.resize(cols, rows) {
                // The PTY already changed. Bytes drawn against the wrong grid
                // cannot be repaired by a later successful resize.
                self.invalid = true;
                self.engine = None;
                return Err(e);
            }
        }
        Ok(())
    }
    pub fn bracketed_paste(&self) -> bool {
        self.engine
            .as_ref()
            .is_some_and(engine::State::bracketed_paste)
    }
    pub fn snapshot(&self) -> Vec<u8> {
        self.snapshot_tail(usize::MAX)
    }
    pub fn snapshot_tail(&self, limit: usize) -> Vec<u8> {
        if self.invalid {
            return Vec::new();
        }
        match &self.engine {
            Some(state) => state.render(limit),
            None => b"\x1bc".to_vec(),
        }
    }
}

#[cfg(all(test, feature = "ghostty-vt"))]
mod tests {
    use super::*;
    #[test]
    fn projection_keeps_palette_overrides_but_not_pty_side_effects() {
        let mut state = TerminalState::new(80, 24, 65536).unwrap();
        state.push(b"\x1b]4;2;rgb:12/34/56\x07\x07\x1b]52;c;ZW1wdHk=\x07\x1b[6ntext");
        let bytes = state.snapshot();
        let snap = String::from_utf8_lossy(&bytes);
        assert!(snap.contains("\x1b]4;2;rgb:12/34/56"));
        assert_eq!(snap.matches("\x1b]4;").count(), 1);
        assert!(!snap.contains("\x1b]52;") && !snap.contains('\x07') && !snap.contains("\x1b[6n"));
    }

    #[test]
    fn pi_after_long_redraw_and_resize() {
        let mut state = TerminalState::new(90, 24, 65536).unwrap();
        for byte in b"\x1b[?1049h\x1b[?1000h\x1b[?1002h\x1b[?1003h\x1b[?1006h\x1b[?2004h" {
            state.push(&[*byte]);
        }
        state.push(&b"\x1b[Hredraw".repeat(250000));
        state.resize(80, 20).unwrap();
        state.push(b"\x1b[Hlatest\x1b[?2004");
        assert!(state.bracketed_paste());
        for snap in [state.snapshot(), state.snapshot_tail(4096)] {
            assert!(snap.starts_with(b"\x1bc"));
            for token in ["?1049h", "?1003h", "?1006h", "latest"] {
                assert!(String::from_utf8_lossy(&snap).contains(token), "{token}");
            }
            assert!(snap.ends_with(b"\x1b[?2004"));
        }
        state.push(b"l");
        assert!(!state.bracketed_paste());
    }
}
