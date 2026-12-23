//! The iTerm2 inline image command Quip sends (OSC 1337 `File=`), the reference agent's
//! `encodeITerm2` with the image's height in cells. iTerm2 draws the image down from the cursor
//! over the cells it covers and leaves the cursor on the image's last row.

use super::Fit;
use std::fmt::Write as _;

/// The most rows iTerm2 gives an inline image: it keeps an image's row within the image in eight
/// bits, and shrinks a taller one to this height.
pub(crate) const MAX_ROWS: u16 = 255;

/// Show the image whose data is `base64`, in any format iTerm2 reads, at the cursor over the
/// cells `fit` names, its shape kept within them from their top left corner. `size` is the
/// number of bytes the data decodes to.
///
/// The reference agent sends `height=auto`, which lets iTerm2 count the rows from the shape at
/// its own cell size: that count is one more than the rows kept for an image whose height
/// limits it, since its columns are rounded up, and differs again when iTerm2's fractional cell
/// size is not the whole pixels the client knows. Naming the rows makes iTerm2 take exactly the
/// kept ones, so the cursor ends on their last row; where the counts agree the image is drawn as
/// with `height=auto`.
pub(crate) fn display(base64: &str, fit: Fit) -> String {
    let mut command = String::with_capacity(base64.len() + 64);
    append(&mut command, base64, fit);
    command
}

/// Draw a fullscreen image at its absolute position after the text frame.
pub(crate) fn place(commands: &mut String, x: u16, y: u16, base64: &str, fit: Fit) {
    let _ = write!(commands, "\x1b[{};{}H", y + 1, x + 1);
    append(commands, base64, fit);
}

fn append(commands: &mut String, base64: &str, fit: Fit) {
    let _ = write!(
        commands,
        "\x1b]1337;File=inline=1;size={};width={};height={}:{base64}\x07",
        decoded_length(base64),
        fit.columns,
        fit.rows,
    );
}

/// How many bytes `base64`, padded standard base64, decodes to.
fn decoded_length(base64: &str) -> usize {
    let padding = base64
        .bytes()
        .rev()
        .take(2)
        .take_while(|&byte| byte == b'=')
        .count();
    (base64.len() / 4 * 3).saturating_sub(padding)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    #[test]
    fn the_command_names_the_size_and_the_cells_kept_for_the_image() {
        assert_eq!(
            display(
                "QUJD",
                Fit {
                    columns: 20,
                    rows: 7
                }
            ),
            "\x1b]1337;File=inline=1;size=3;width=20;height=7:QUJD\x07"
        );
    }

    #[test]
    fn the_size_is_the_decoded_length() {
        for length in 0..12 {
            let bytes = vec![7u8; length];
            let base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            assert_eq!(decoded_length(&base64), length, "{base64:?}");
        }
        let large = base64::engine::general_purpose::STANDARD.encode(vec![1u8; 70_001]);
        let fit = Fit {
            columns: 60,
            rows: 30,
        };
        assert!(
            display(&large, fit)
                .starts_with("\x1b]1337;File=inline=1;size=70001;width=60;height=30:")
        );
    }
}
