//! Content mixes: sizes and rates for each part of a user turn.

/// An inclusive size range in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bytes {
    pub low: u64,
    pub high: u64,
}

const fn bytes(low: u64, high: u64) -> Bytes {
    Bytes { low, high }
}

const KIB: u64 = 1024;

/// Sizes and rates for one kind of history. Rates are per mille of user
/// turns unless noted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mix {
    /// User prompt text.
    pub prompt: Bytes,
    pub cjk: u32,
    pub emoji: u32,
    pub combining: u32,
    /// One 10,000-character line without spaces.
    pub long_line: u32,
    /// A pasted document stored as a text blob with a 16 KiB preview.
    pub paste: u32,
    pub paste_size: Bytes,
    /// Reasoning text of each assistant step.
    pub reasoning: Bytes,
    /// Reasoning stored as a thinking blob instead.
    pub thinking_blob: u32,
    pub thinking_blob_size: Bytes,
    /// Lines of the final answer of a turn.
    pub answer_lines: (usize, usize),
    /// Assistant steps that call tools before the final answer.
    pub tool_steps: (usize, usize),
    /// Calls per tool step.
    pub calls: (usize, usize),
    /// Inline tool results (drawn on a log scale).
    pub result: Bytes,
    /// A result stored as a text blob instead.
    pub result_blob: u32,
    pub result_blob_size: Bytes,
    /// A result reported as a tool error.
    pub tool_error: u32,
    /// One image every this many user turns, while the active window has room.
    /// Zero places none.
    pub image_stride: u32,
    pub image_size: Bytes,
    /// Interrupted assistant output instead of a turn's answer, per mille of
    /// nodes.
    pub interrupted: u32,
    /// A shell command the user ran directly, before the prompt, per mille of
    /// nodes.
    pub user_shell: u32,
    /// A displayed custom message after a turn, per mille of nodes.
    pub custom: u32,
    /// A tree label on the turn's prompt, per mille of nodes.
    pub label: u32,
    /// An abandoned side branch of 2 to 6 nodes beside a turn, per mille of
    /// user turns.
    pub fork: u32,
}

impl Mix {
    /// The defaults of the performance design: prompts of 30-600 bytes,
    /// reasoning of 200-6,000 bytes, answers of 20-200 lines and 0-4 tool calls
    /// per step with results of 100 B to 64 KiB.
    pub fn standard() -> Self {
        Self {
            prompt: bytes(30, 600),
            cjk: 10,
            emoji: 10,
            combining: 10,
            long_line: 5,
            paste: 5,
            paste_size: bytes(20 * KIB, 200 * KIB),
            reasoning: bytes(200, 6_000),
            thinking_blob: 20,
            thinking_blob_size: bytes(16 * KIB + 1, 64 * KIB),
            answer_lines: (20, 200),
            tool_steps: (0, 3),
            calls: (1, 4),
            result: bytes(100, 64 * KIB),
            result_blob: 20,
            result_blob_size: bytes(64 * KIB, 256 * KIB),
            tool_error: 30,
            image_stride: 16,
            image_size: bytes(10_000, 200_000),
            interrupted: 3,
            user_shell: 10,
            custom: 5,
            label: 2,
            fork: 50,
        }
    }

    /// Short turns for the shared tail and small host sessions: about 320
    /// nodes per 25K nominal tokens, no blobs except images, and rare
    /// characters often enough that the attached window shows them.
    pub fn light() -> Self {
        Self {
            prompt: bytes(20, 280),
            cjk: 40,
            emoji: 40,
            combining: 30,
            long_line: 30,
            paste: 0,
            paste_size: bytes(0, 0),
            reasoning: bytes(30, 240),
            thinking_blob: 0,
            thinking_blob_size: bytes(0, 0),
            answer_lines: (1, 5),
            tool_steps: (0, 2),
            calls: (1, 2),
            result: bytes(40, 360),
            result_blob: 0,
            result_blob_size: bytes(0, 0),
            tool_error: 30,
            image_stride: 24,
            image_size: bytes(10_000, 60_000),
            interrupted: 10,
            user_shell: 20,
            custom: 10,
            label: 10,
            fork: 0,
        }
    }

    /// The `tiny` profile: about 170 nominal tokens per node, with every kind
    /// of content a small transcript shows.
    pub fn tiny() -> Self {
        Self {
            prompt: bytes(30, 400),
            reasoning: bytes(60, 520),
            answer_lines: (3, 14),
            result: bytes(80, 1_400),
            image_stride: 6,
            ..Self::light()
        }
    }

    /// A long-running goal: few prompts, many tool steps per turn.
    pub fn goal() -> Self {
        Self {
            tool_steps: (3, 12),
            answer_lines: (10, 60),
            ..Self::standard()
        }
    }
}
