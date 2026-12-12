//! The iTerm2 inline image command Quip sends (OSC 1337 `File=`), the reference agent's
//! `encodeITerm2`. iTerm2 draws the image down from the cursor over the cells it covers and
//! leaves the cursor on the image's last row.

/// Show the image whose data is `base64`, in any format iTerm2 reads, at the cursor:
/// `columns` cells wide and as many rows tall as its shape needs (`height=auto`). `size` is the
/// number of bytes the data decodes to.
pub(crate) fn display(base64: &str, columns: u16) -> String {
    format!(
        "\x1b]1337;File=inline=1;size={};width={columns};height=auto:{base64}\x07",
        decoded_length(base64)
    )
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
    fn the_command_names_the_size_and_width_and_lets_the_height_follow() {
        assert_eq!(
            display("QUJD", 20),
            "\x1b]1337;File=inline=1;size=3;width=20;height=auto:QUJD\x07"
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
        assert!(
            display(&large, 60)
                .starts_with("\x1b]1337;File=inline=1;size=70001;width=60;height=auto:")
        );
    }
}
