//! Set only the window title (OSC 2). A title stack lets the shell or
//! editor regain its previous title on exit and suspension.
use super::*;

#[derive(Default)]
pub(super) struct Title {
    last: Option<String>,
}

impl Title {
    pub(super) fn set(&mut self, out: &mut impl Write, title: String) -> io::Result<()> {
        if self.last.as_ref() == Some(&title) {
            return Ok(());
        }
        if self.last.is_none() {
            out.write_all(b"\x1b[22;2t")?;
        }
        self.last = Some(title);
        write!(out, "\x1b]2;{}\x1b\\", self.last.as_deref().unwrap())?;
        out.flush()
    }

    pub(super) fn restore(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.last.take().is_some() {
            out.write_all(b"\x1b[23;2t")?;
            out.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_once_skips_duplicates_and_restores_once() {
        let mut out = Vec::new();
        let mut title = Title::default();
        title.restore(&mut out).unwrap();
        for text in ["First", "First", "Second"] {
            title.set(&mut out, text.into()).unwrap();
        }
        title.restore(&mut out).unwrap();
        title.restore(&mut out).unwrap();
        assert_eq!(
            out,
            b"\x1b[22;2t\x1b]2;First\x1b\\\x1b]2;Second\x1b\\\x1b[23;2t"
        );
    }
}
