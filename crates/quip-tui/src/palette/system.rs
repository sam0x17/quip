//! System theme contrast rules from upstream 1.8.0 (see crate's UPSTREAM-LICENSE).

use super::{Reports, Rgb, display_color, oklab};
use crate::theme::Appearance;
use ratatui::style::{Color, Modifier, Style};

pub(super) type Styles = [Style; ROLE_COUNT];

#[derive(Clone, Copy)]
struct ColorFamily {
    hue: f64,
    min: f64,
    max: f64,
    slot: u8,
}

impl ColorFamily {
    const fn new(hue: f64, min: f64, max: f64, slot: u8) -> Self {
        Self {
            hue,
            min,
            max,
            slot,
        }
    }

    fn weight(self, lightness: f64) -> f64 {
        let floor = self.min / self.max;
        floor + (1.0 - floor) * bell_weight(lightness)
    }
}

#[derive(Clone, Copy)]
struct Curve {
    coefficients: [f64; 6],
    reachable: [f64; 2],
}

impl Curve {
    const fn new(coefficients: [f64; 6], reachable: [f64; 2]) -> Self {
        Self {
            coefficients,
            reachable,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Effect {
    Foreground,
    Body,
    Background,
}

struct Role {
    family: Family,
    slot: u8,
    effect: Effect,
    rules: &'static [(Level, &'static [Token])],
}

impl Role {
    const fn new(
        family: Family,
        slot: Option<u8>,
        effect: Effect,
        rules: &'static [(Level, &'static [Token])],
    ) -> Self {
        let slot = match slot {
            Some(slot) => slot,
            None => FAMILIES[family as usize].slot,
        };
        Self {
            family,
            slot,
            effect,
            rules,
        }
    }
}
#[derive(Clone, Copy)]
#[repr(usize)]
enum Family {
    Neutral,
    Blue,
    Green,
    Red,
    Yellow,
    Orange,
    Violet,
    Calamine,
    ThinkingSlate,
    ThinkingBlue,
    ThinkingPeriwinkle,
    VividViolet,
    Magenta,
    ThinkingRed,
}

#[derive(Clone, Copy)]
#[repr(usize)]
enum Level {
    Panel,
    Track,
    Thinking0,
    Thinking1,
    Thinking2,
    Thinking3,
    Thinking4,
    Thinking5,
    Thinking6,
    Subtle,
    Thumb,
    Readable,
    Emphasis,
    TextOnPanel,
    Text,
}

const FAMILIES: [ColorFamily; 14] = [
    ColorFamily::new(231.49, 0.02, 0.08, 8), // neutral
    ColorFamily::new(231.49, 0.1, 0.68, 4),  // blue
    ColorFamily::new(158.68, 0.1, 0.76, 2),  // green
    ColorFamily::new(20.0, 0.1, 0.92, 1),    // red
    ColorFamily::new(82.36, 0.5, 1.0, 3),    // yellow
    ColorFamily::new(52.0, 0.12, 0.85, 3),   // orange
    ColorFamily::new(295.0, 0.2, 0.6, 5),    // violet
    ColorFamily::new(202.43, 0.1, 0.74, 6),  // calamine
    ColorFamily::new(231.49, 0.08, 0.2, 4),  // thinkingSlate
    ColorFamily::new(231.49, 0.2, 0.45, 4),  // thinkingBlue
    ColorFamily::new(263.25, 0.3, 0.6, 6),   // thinkingPeriwinkle
    ColorFamily::new(295.0, 0.4, 0.75, 5),   // vivid violet
    ColorFamily::new(337.5, 0.5, 0.85, 13),  // magenta
    ColorFamily::new(20.0, 0.95, 1.0, 1),    // thinkingRed
];

#[rustfmt::skip]
const CURVES: [[Curve; 2]; 15] = [
    [ // panel
        Curve::new([0.29131, -0.39746, 2.33185, -0.85524, -1.2076, 0.86276], [0.0, 0.979]),
        Curve::new([-3.74073, 27.94549, -78.44258, 112.6798, -79.60015, 22.11277], [0.348, 1.0]),
    ],
    [ // track
        Curve::new([0.39028, -0.23015, 0.83573, 2.43829, -4.38292, 2.01582], [0.0, 0.946]),
        Curve::new([-5.24921, 38.37322, -107.28833, 152.10005, -106.17127, 29.18061], [0.368, 1.0]),
    ],
    [ // thinking0
        Curve::new([0.52988, -0.05809, -0.30924, 4.63567, -6.52933, 2.89108], [0.0, 0.873]),
        Curve::new([-28.27749, 182.85284, -469.62416, 603.15916, -384.59976, 97.35147], [0.51, 1.0]),
    ],
    [ // thinking1
        Curve::new([0.55278, -0.03667, -0.45659, 4.95347, -6.90265, 3.0706], [0.0, 0.858]),
        Curve::new([-37.10484, 235.86282, -596.62344, 754.3633, -474.00763, 118.3551], [0.535, 1.0]),
    ],
    [ // thinking2
        Curve::new([0.57486, -0.01765, -0.58987, 5.25227, -7.27175, 3.25532], [0.0, 0.842]),
        Curve::new([-59.89653, 377.05024, -945.07843, 1182.03145, -734.96375, 181.68658], [0.556, 1.0]),
    ],
    [ // thinking3
        Curve::new([0.59621, -0.00062, -0.71148, 5.53588, -7.6392, 3.44606], [0.0, 0.827]),
        Curve::new([-72.07122, 445.84082, -1099.57352, 1353.88793, -829.53392, 202.26164], [0.58, 1.0]),
    ],
    [ // thinking4
        Curve::new([0.61691, 0.01462, -0.82288, 5.80651, -8.00641, 3.64333], [0.0, 0.811]),
        Curve::new([-110.14338, 674.21488, -1645.75941, 2004.32367, -1215.15899, 293.3183], [0.6, 1.0]),
    ],
    [ // thinking5
        Curve::new([0.63702, 0.02826, -0.92498, 6.06465, -8.37246, 3.84651], [0.0, 0.795]),
        Curve::new([-175.47701, 1063.54495, -2570.70594, 3098.80776, -1860.15527, 444.76392], [0.62, 1.0]),
    ],
    [ // thinking6
        Curve::new([0.65658, 0.04044, -1.01835, 6.30989, -8.73529, 4.05439], [0.0, 0.779]),
        Curve::new([-183.81712, 1094.70055, -2602.68539, 3088.71276, -1826.91131, 430.75931], [0.643, 1.0]),
    ],
    [ // subtle
        Curve::new([0.56762, -0.02475, -0.5383, 5.12628, -7.10931, 3.17324], [0.0, 0.848]),
        Curve::new([-232.85459, 1376.54473, -3249.11801, 3827.91186, -2248.29472, 526.55751], [0.657, 1.0]),
    ],
    [ // thumb
        Curve::new([0.60323, 0.00278, -0.73328, 5.57157, -7.68067, 3.46933], [0.0, 0.823]),
        Curve::new([-82.89897, 511.01355, -1255.98095, 1540.76821, -940.68087, 228.58523], [0.586, 1.0]),
    ],
    [ // readable
        Curve::new([0.66937, 0.04704, -1.06871, 6.43941, -8.9332, 4.17229], [0.0, 0.77]),
        Curve::new([-1554.52576, 8733.56817, -19604.93507, 21977.72696, -12300.99599, 2749.81288], [0.751, 1.0]),
    ],
    [ // emphasis
        Curve::new([0.7303, 0.07695, -1.31626, 7.1681, -10.14436, 4.92846], [0.0, 0.712]),
        Curve::new([-4948.31942, 26870.91986, -58334.48399, 63280.17197, -34298.01053, 7430.30146], [0.811, 1.0]),
    ],
    [ // textOnPanel
        Curve::new([0.86713, 0.05232, -0.89428, 4.79014, -5.5432, 1.75023], [0.0, 0.542]),
        Curve::new([-8570.89457, 43954.60805, -90084.00702, 92220.6791, -47152.15802, 9632.27113], [0.867, 1.0]),
    ],
    [ // text
        Curve::new([0.89242, 0.02311, -0.44862, 2.34417, -0.06084, -2.63844], [0.0, 0.5]),
        Curve::new([-2004.67048, 6664.47299, -6060.70202, -1792.61209, 5133.82359, -1939.85583], [0.894, 1.0]),
    ],
];

const BACKGROUND: &[Token] = &[Token::Terminal];
const SELECTED_BG: &[Token] = &[Token::SelectedBg];
const USER_MESSAGE_BG: &[Token] = &[Token::UserMessageBg];
const TOOL_PANELS: &[Token] = &[
    Token::ToolPendingBg,
    Token::ToolSuccessBg,
    Token::ToolErrorBg,
];
const ACCENT_SURFACES: &[Token] = &[
    Token::Terminal,
    Token::SelectedBg,
    Token::ToolPendingBg,
    Token::ToolSuccessBg,
    Token::ToolErrorBg,
];
const MUTED_SURFACES: &[Token] = &[
    Token::Terminal,
    Token::SelectedBg,
    Token::CustomMessageBg,
    Token::ToolPendingBg,
    Token::ToolSuccessBg,
    Token::ToolErrorBg,
];
const CUSTOM_AND_TOOL_PANELS: &[Token] = &[
    Token::CustomMessageBg,
    Token::ToolPendingBg,
    Token::ToolSuccessBg,
    Token::ToolErrorBg,
];
const TOOL_SURFACES: &[Token] = &[
    Token::Terminal,
    Token::ToolPendingBg,
    Token::ToolSuccessBg,
    Token::ToolErrorBg,
];
const MESSAGE_SURFACES: &[Token] = &[
    Token::Terminal,
    Token::UserMessageBg,
    Token::CustomMessageBg,
];
const MESSAGE_AND_TOOL_SURFACES: &[Token] = &[
    Token::Terminal,
    Token::UserMessageBg,
    Token::CustomMessageBg,
    Token::ToolPendingBg,
    Token::ToolSuccessBg,
    Token::ToolErrorBg,
];
const SEARCH_MATCH_BG: &[Token] = &[Token::SearchMatchBg];
const SCROLLBAR_TRACK: &[Token] = &[Token::ScrollbarTrack];

// Derive the role lookup and evaluation order from a single definition.
// Each role follows the surfaces that its contrast rules reference.
macro_rules! system_roles {
    ($($token:ident $name:literal => $family:path, $slot:expr, $effect:path, $rules:expr),+ $(,)?) => {
        #[derive(Clone, Copy)]
        #[repr(usize)]
        enum Token {
            Terminal,
            $($token,)+
            Count,
        }

        pub(super) const ROLE_COUNT: usize = Token::Count as usize;
        const ROLES: [Role; ROLE_COUNT - 1] = [
            $(Role::new($family, $slot, $effect, $rules),)+
        ];

        pub(super) fn index(name: &str) -> Option<usize> {
            match name {
                $($name => Some(Token::$token as usize),)+
                _ => None,
            }
        }
    };
}

system_roles! {
    UserMessageBg "userMessageBg" => Family::Blue, None, Effect::Background, &[(Level::Panel, BACKGROUND)],
    ToolPendingBg "toolPendingBg" => Family::Neutral, None, Effect::Background, &[(Level::Panel, BACKGROUND)],
    ToolSuccessBg "toolSuccessBg" => Family::Green, None, Effect::Background, &[(Level::Panel, BACKGROUND)],
    ToolErrorBg "toolErrorBg" => Family::Red, None, Effect::Background, &[(Level::Panel, BACKGROUND)],
    SelectedBg "selectedBg" => Family::Blue, None, Effect::Background, &[(Level::Panel, BACKGROUND)],
    SearchMatchBg "searchMatchBg" => Family::Orange, Some(3), Effect::Background, &[(Level::Panel, BACKGROUND)],
    CustomMessageBg "customMessageBg" => Family::Violet, None, Effect::Background, &[(Level::Panel, BACKGROUND)],
    Text "text" =>
        Family::Neutral, None, Effect::Body, &[(Level::Text, BACKGROUND), (Level::TextOnPanel, SELECTED_BG)],
    UserMessageText "userMessageText" =>
        Family::Neutral, None, Effect::Body, &[(Level::TextOnPanel, USER_MESSAGE_BG)],
    ToolTitle "toolTitle" => Family::Neutral, None, Effect::Body, &[(Level::TextOnPanel, TOOL_PANELS)],
    Accent "accent" => Family::Violet, None, Effect::Foreground, &[(Level::Readable, ACCENT_SURFACES)],
    Success "success" => Family::Green, None, Effect::Foreground, &[(Level::Readable, ACCENT_SURFACES)],
    Error "error" => Family::Red, None, Effect::Foreground, &[(Level::Readable, ACCENT_SURFACES)],
    Warning "warning" => Family::Yellow, None, Effect::Foreground, &[(Level::Readable, ACCENT_SURFACES)],
    Muted "muted" => Family::Neutral, None, Effect::Foreground, &[(Level::Readable, MUTED_SURFACES)],
    Dim "dim" => Family::Neutral, None, Effect::Foreground, &[(Level::Subtle, MUTED_SURFACES)],
    ThinkingText "thinkingText" => Family::Neutral, None, Effect::Foreground, &[(Level::Readable, BACKGROUND)],
    CustomMessageText "customMessageText" =>
        Family::Neutral, None, Effect::Foreground, &[(Level::Readable, CUSTOM_AND_TOOL_PANELS)],
    CustomMessageLabel "customMessageLabel" =>
        Family::Violet, None, Effect::Foreground, &[(Level::Readable, MUTED_SURFACES)],
    ToolOutput "toolOutput" => Family::Neutral, None, Effect::Foreground, &[(Level::Readable, TOOL_SURFACES)],
    MdHeading "mdHeading" => Family::VividViolet, None, Effect::Foreground, &[(Level::Emphasis, MESSAGE_SURFACES)],
    MdLink "mdLink" => Family::Magenta, None, Effect::Foreground, &[(Level::Emphasis, MESSAGE_SURFACES)],
    MdLinkUrl "mdLinkUrl" => Family::Neutral, None, Effect::Foreground, &[(Level::Readable, MESSAGE_SURFACES)],
    MdCode "mdCode" => Family::Magenta, None, Effect::Foreground, &[(Level::Emphasis, MESSAGE_SURFACES)],
    MdQuote "mdQuote" => Family::Neutral, None, Effect::Foreground, &[(Level::Readable, MESSAGE_SURFACES)],
    MdCodeBlockBorder "mdCodeBlockBorder" =>
        Family::Neutral, None, Effect::Foreground, &[(Level::Readable, MESSAGE_SURFACES)],
    MdListBullet "mdListBullet" =>
        Family::Violet, None, Effect::Foreground, &[(Level::Readable, MESSAGE_SURFACES)],
    MdCodeBlock "mdCodeBlock" =>
        Family::Neutral, None, Effect::Body, &[(Level::Emphasis, MESSAGE_SURFACES)],
    ToolDiffAdded "toolDiffAdded" => Family::Green, None, Effect::Foreground, &[(Level::Readable, TOOL_SURFACES)],
    ToolDiffRemoved "toolDiffRemoved" =>
        Family::Red, None, Effect::Foreground, &[(Level::Readable, TOOL_SURFACES)],
    ToolDiffContext "toolDiffContext" =>
        Family::Neutral, None, Effect::Foreground, &[(Level::Readable, TOOL_SURFACES)],
    SyntaxComment "syntaxComment" =>
        Family::Neutral, None, Effect::Foreground, &[(Level::Readable, MESSAGE_AND_TOOL_SURFACES)],
    SyntaxKeyword "syntaxKeyword" =>
        Family::Blue, None, Effect::Foreground, &[(Level::Readable, MESSAGE_AND_TOOL_SURFACES)],
    SyntaxFunction "syntaxFunction" =>
        Family::Yellow, None, Effect::Foreground, &[(Level::Readable, MESSAGE_AND_TOOL_SURFACES)],
    SyntaxVariable "syntaxVariable" =>
        Family::Calamine, None, Effect::Foreground, &[(Level::Readable, MESSAGE_AND_TOOL_SURFACES)],
    SyntaxString "syntaxString" =>
        Family::Orange, Some(2), Effect::Foreground, &[(Level::Readable, MESSAGE_AND_TOOL_SURFACES)],
    SyntaxNumber "syntaxNumber" =>
        Family::Green, Some(5), Effect::Foreground, &[(Level::Readable, MESSAGE_AND_TOOL_SURFACES)],
    SyntaxType "syntaxType" =>
        Family::Violet, None, Effect::Foreground, &[(Level::Readable, MESSAGE_AND_TOOL_SURFACES)],
    SyntaxOperator "syntaxOperator" =>
        Family::Neutral, None, Effect::Foreground, &[(Level::Readable, MESSAGE_AND_TOOL_SURFACES)],
    SyntaxPunctuation "syntaxPunctuation" =>
        Family::Neutral, None, Effect::Foreground, &[(Level::Readable, MESSAGE_AND_TOOL_SURFACES)],
    SearchMatchText "searchMatchText" =>
        Family::Neutral, None, Effect::Foreground, &[(Level::Readable, SEARCH_MATCH_BG)],
    BashMode "bashMode" => Family::Green, None, Effect::Foreground, &[(Level::Readable, BACKGROUND)],
    Border "border" => Family::Blue, None, Effect::Foreground, &[(Level::Readable, BACKGROUND)],
    BorderAccent "borderAccent" => Family::Violet, None, Effect::Foreground, &[(Level::Readable, BACKGROUND)],
    BorderMuted "borderMuted" => Family::Neutral, None, Effect::Foreground, &[(Level::Subtle, BACKGROUND)],
    MdQuoteBorder "mdQuoteBorder" =>
        Family::Neutral, None, Effect::Foreground, &[(Level::Readable, MESSAGE_AND_TOOL_SURFACES)],
    MdHr "mdHr" => Family::Neutral, None, Effect::Foreground, &[(Level::Readable, MESSAGE_AND_TOOL_SURFACES)],
    ScrollbarTrack "scrollbarTrack" => Family::Neutral, None, Effect::Foreground, &[(Level::Track, BACKGROUND)],
    ScrollbarThumb "scrollbarThumb" =>
        Family::Neutral, None, Effect::Foreground, &[(Level::Thumb, SCROLLBAR_TRACK)],
    ThinkingOff "thinkingOff" => Family::Neutral, None, Effect::Foreground, &[(Level::Thinking0, BACKGROUND)],
    ThinkingMinimal "thinkingMinimal" =>
        Family::ThinkingSlate, None, Effect::Foreground, &[(Level::Thinking1, BACKGROUND)],
    ThinkingLow "thinkingLow" => Family::ThinkingBlue, None, Effect::Foreground, &[(Level::Thinking2, BACKGROUND)],
    ThinkingMedium "thinkingMedium" =>
        Family::ThinkingPeriwinkle, None, Effect::Foreground, &[(Level::Thinking3, BACKGROUND)],
    ThinkingHigh "thinkingHigh" =>
        Family::VividViolet, None, Effect::Foreground, &[(Level::Thinking4, BACKGROUND)],
    ThinkingXhigh "thinkingXhigh" =>
        Family::Magenta, None, Effect::Foreground, &[(Level::Thinking5, BACKGROUND)],
    ThinkingMax "thinkingMax" => Family::ThinkingRed, None, Effect::Foreground, &[(Level::Thinking6, BACKGROUND)],
}

pub(super) fn fallback(index: usize) -> Style {
    let role = &ROLES[index - 1];
    let style = Style::default();
    if role.effect == Effect::Background {
        style
    } else if !matches!(role.family, Family::Neutral) {
        style.fg(Color::Indexed(role.slot))
    } else if role.effect != Effect::Body {
        style.add_modifier(Modifier::DIM)
    } else {
        style
    }
}

#[derive(Clone, Copy)]
struct Source {
    hue: f64,
    saturation: f64,
    lightness: f64,
    chroma: f64,
}

impl From<Rgb> for Source {
    fn from(color: Rgb) -> Self {
        let [hue, saturation, lightness] = oklab::to_hsl(color);
        let [_, a, b] = oklab::to_lab(color);
        Self {
            hue,
            saturation,
            lightness,
            chroma: a.hypot(b),
        }
    }
}

impl Source {
    fn paint(self, family: ColorFamily, l: f64) -> Rgb {
        let weight = (family.weight(l) / family.weight(self.lightness)).min(1.0);
        let color = oklab::from_hsl(self.hue, self.saturation * weight, l);
        let cap = self.chroma * weight;
        let [l, a, b] = oklab::to_lab(color);
        if a.hypot(b) <= cap {
            color
        } else {
            oklab::from_lch(l, cap, self.hue)
        }
    }
}

struct TerminalTheme {
    background: Rgb,
    foreground: Option<Rgb>,
    palette: Option<[Source; 16]>,
    dark: bool,
}

impl TerminalTheme {
    fn extreme_lightness(&self) -> f64 {
        if self.dark { 1.0 } else { 0.0 }
    }

    fn extreme_text(&self) -> Rgb {
        if self.dark { [255; 3] } else { [0; 3] }
    }

    fn target(&self, level: Level, surface: f64, relax: f64) -> Option<f64> {
        let appearance = usize::from(!self.dark);
        let target = |level: Level| {
            let curve = CURVES[level as usize][appearance];
            if surface < curve.reachable[0] || surface > curve.reachable[1] {
                return None;
            }
            Some(
                curve
                    .coefficients
                    .into_iter()
                    .enumerate()
                    .map(|(power, coefficient)| coefficient * surface.powi(power as i32))
                    .sum(),
            )
        };
        let reached = target(level);
        if reached.is_none() && relax == 0.0 {
            return None;
        }
        let extreme = self.extreme_lightness();
        let distance = reached.unwrap_or(extreme) - surface;
        let floor_level = if self.dark {
            Level::Readable
        } else {
            Level::Subtle
        };
        let floor = target(floor_level).unwrap_or(extreme) - surface;
        let compressed = if distance.abs() > floor.abs() {
            distance - (distance - floor) * relax.min(1.0)
        } else {
            distance
        };
        let lightness = surface + compressed * (1.0 - (relax - 1.0).max(0.0));
        (0.0..=1.0).contains(&lightness).then_some(lightness)
    }

    fn extremum(&self, best: f64, candidate: f64) -> f64 {
        if self.dark {
            best.max(candidate)
        } else {
            best.min(candidate)
        }
    }

    fn lightness(
        &self,
        colors: &[Rgb; ROLE_COUNT],
        role: &Role,
        override_level: Option<Level>,
        relax: f64,
    ) -> Option<f64> {
        let mut best = if self.dark { 0.0 } else { 1.0 };
        for (level, surfaces) in role.rules {
            for &surface in *surfaces {
                let needed = self.target(
                    override_level.unwrap_or(*level),
                    lab_lightness(colors[surface as usize]),
                    relax,
                )?;
                best = self.extremum(best, needed);
            }
        }
        Some(best)
    }

    fn colors(&self, relax: f64) -> Option<[Rgb; ROLE_COUNT]> {
        let mut colors = [self.background; ROLE_COUNT];
        for (index, role) in ROLES.iter().enumerate() {
            let lightness = self.lightness(&colors, role, None, relax)?;
            let color = |lightness: f64| {
                let lightness = oklab::hsl_lightness(lightness);
                let family = FAMILIES[role.family as usize];
                // Many terminals report the same magenta hue for both ANSI
                // slots. Keep headings violet against magenta inline text.
                if let Some(palette) = &self.palette
                    && index + 1 != Token::MdHeading as usize
                {
                    palette[usize::from(role.slot)].paint(family, lightness)
                } else {
                    let saturation =
                        family.min + (family.max - family.min) * bell_weight(lightness);
                    oklab::from_hsl(family.hue, saturation, lightness)
                }
            };
            let mut rgb = color(lightness);
            if role.effect == Effect::Background
                && contrast(rgb, self.extreme_text()) < MIN_CONTRAST
            {
                let readable = |candidate| contrast(candidate, self.extreme_text()) >= MIN_CONTRAST;
                rgb = between(lab_lightness(self.background), lightness, color, readable);
            }
            colors[index + 1] = rgb;
        }
        Some(colors)
    }

    fn body_color(
        &self,
        role: &Role,
        index: usize,
        colors: &[Rgb; ROLE_COUNT],
        relax: f64,
    ) -> Option<Rgb> {
        let mut color = colors[index];
        if let Some(foreground) = self.foreground
            && let Some(needed) = self.lightness(colors, role, Some(Level::Emphasis), relax)
        {
            let l = lab_lightness(foreground);
            if self.extremum(l, needed) == l {
                return None;
            }
            color = Source::from(foreground).paint(
                FAMILIES[Family::Neutral as usize],
                oklab::hsl_lightness(needed),
            );
        }
        let readable = |candidate| {
            role.rules.iter().all(|(_, surfaces)| {
                surfaces
                    .iter()
                    .all(|surface| contrast(candidate, colors[*surface as usize]) >= MIN_CONTRAST)
            })
        };
        if readable(color) {
            return Some(color);
        }
        let [hue, saturation, lightness] = oklab::to_hsl(color);
        let at = |l| oklab::from_hsl(hue, saturation, l);
        let extreme = self.extreme_lightness();
        if !readable(at(extreme)) {
            return Some(at(extreme));
        }
        Some(between(extreme, lightness, at, readable))
    }

    fn styles(&self, truecolor: bool) -> Option<Styles> {
        let mut relaxation = 0.0;
        let mut colors = self.colors(0.0);
        if colors.is_none() {
            let mut low = 0.0;
            relaxation = 2.0;
            colors = self.colors(relaxation);
            for _ in 0..20 {
                let mid = (low + relaxation) / 2.0;
                if let Some(attempt) = self.colors(mid) {
                    relaxation = mid;
                    colors = Some(attempt);
                } else {
                    low = mid;
                }
            }
        }
        let colors = colors?;
        let mut styles = [Style::default(); ROLE_COUNT];
        for (index, role) in ROLES.iter().enumerate() {
            let index = index + 1;
            let color = match role.effect {
                Effect::Body => self.body_color(role, index, &colors, relaxation),
                _ => Some(colors[index]),
            };
            if let Some(rgb) = color {
                let color = display_color(rgb, truecolor);
                styles[index] = if role.effect == Effect::Background {
                    Style::default().bg(color)
                } else {
                    Style::default().fg(color)
                };
            }
        }
        Some(styles)
    }
}

const MIN_CONTRAST: f64 = 4.5;

/// The upstream `terminalAppearance`: whether the reported background is a dark or light terminal's.
/// `None` until the terminal reports its background.
pub(super) fn terminal_appearance(reports: &Reports) -> Option<Appearance> {
    let background = reports.background?;
    Some(if is_dark(background, reports.foreground) {
        Appearance::Dark
    } else {
        Appearance::Light
    })
}

/// A foreground clearly lighter than the background marks a dark terminal, and a clearly darker
/// one a light terminal, when text of that kind would be readable. Otherwise the background is
/// dark when white text contrasts with it at least as well as black text.
fn is_dark(background: Rgb, foreground: Option<Rgb>) -> bool {
    let white = contrast([255; 3], background);
    let black = contrast([0; 3], background);
    foreground
        .map(|color| lab_lightness(color) - lab_lightness(background))
        .filter(|difference| difference.abs() > 0.05)
        .map(|difference| difference > 0.0)
        .filter(|dark| if *dark { white } else { black } >= MIN_CONTRAST)
        .unwrap_or(white >= black)
}

pub(super) fn solve(reports: &Reports, truecolor: bool) -> Option<Styles> {
    let background = reports.background?;
    let foreground = reports.foreground;
    let palette = if reports.palette.iter().all(Option::is_some) {
        Some(
            reports
                .palette
                .map(|color| Source::from(color.unwrap_or_default())),
        )
    } else {
        None
    };
    TerminalTheme {
        background,
        foreground,
        palette,
        dark: is_dark(background, foreground),
    }
    .styles(truecolor)
}

fn between(
    mut good: f64,
    mut bad: f64,
    paint: impl Fn(f64) -> Rgb,
    usable: impl Fn(Rgb) -> bool,
) -> Rgb {
    for _ in 0..20 {
        let middle = (good + bad) / 2.0;
        if usable(paint(middle)) {
            good = middle;
        } else {
            bad = middle;
        }
    }
    paint(good)
}

fn lab_lightness(rgb: Rgb) -> f64 {
    oklab::to_lab(rgb)[0]
}

fn bell_weight(lightness: f64) -> f64 {
    let gaussian = |x: f64| (-(x - 0.5).powi(2) / 0.125).exp();
    (gaussian(lightness) - gaussian(0.0)) / (1.0 - gaussian(0.0))
}

pub(super) fn contrast(a: Rgb, b: Rgb) -> f64 {
    let luminance = |rgb: Rgb| {
        let [r, g, b] = rgb.map(oklab::linearize);
        0.2126 * r + 0.7152 * g + 0.0722 * b
    };
    let first = luminance(a);
    let second = luminance(b);
    (first.max(second) + 0.05) / (first.min(second) + 0.05)
}

#[test]
fn system_markdown_contrasts_with_both_sides_of_the_conversation() {
    use super::fixtures;
    let rgb = |color| {
        let Some(Color::Rgb(r, g, b)) = color else {
            panic!("expected true color")
        };
        [r, g, b]
    };
    for reports in [fixtures::dark(), fixtures::light()] {
        let styles = solve(&reports, true).unwrap();
        for background in [
            reports.background.unwrap(),
            rgb(styles[Token::UserMessageBg as usize].bg),
        ] {
            let plain = match styles[Token::MdCodeBlock as usize].fg {
                Some(Color::Rgb(r, g, b)) => [r, g, b],
                None => reports.foreground.unwrap(),
                _ => panic!("expected true color"),
            };
            assert!(contrast(plain, background) >= MIN_CONTRAST);
            for name in ["mdHeading", "mdLink", "mdCode"] {
                let foreground = rgb(styles[index(name).unwrap()].fg);
                let ratio = contrast(foreground, background);
                assert!(
                    ratio >= 4.5,
                    "{name} {foreground:?} on {background:?} has contrast {ratio}"
                );
            }
        }
    }
}
