//! 24×24 Lucide stroke icons matching the AetherFlow UI v2 design system.
//!
//! Shapes follow the Lucide icon set (ISC License; license text ships in
//! `public/LICENSE-Lucide.txt`). Each icon draws with `currentColor` strokes
//! and sizes cleanly via `.af-icon`, `.af-icon--sm`, or `.af-icon--lg`.

use leptos::prelude::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconName {
    Home,
    Compass,
    MessageSquare,
    CircleAlert,
    Tv,
    Film,
    Radio,
    Hash,
    Play,
    Search,
    Send,
    Plus,
    RefreshCw,
    ExternalLink,
    Check,
    X,
    ChevronRight,
    ChevronLeft,
    ChevronDown,
    PanelLeft,
    PanelLeftOpen,
    PanelLeftClose,
    Sun,
    Moon,
    LogOut,
    Menu,
    Pin,
    Trash2,
    Pencil,
    CornerDownRight,
    ThumbsUp,
    ThumbsDown,
    Clock,
    Users,
    ShieldCheck,
    TriangleAlert,
    Info,
    Sparkles,
    Lock,
    Link,
    Unlink,
    Monitor,
    Smartphone,
    Laptop,
    Globe,
    Cast,
    HardDrive,
    SlidersHorizontal,
    Tag,
    Star,
    Calendar,
    Filter,
    ArrowUp,
    Eye,
    EyeOff,
    ArrowDown,
    MoreHorizontal,
    Bell,
    BookOpen,
    Copy,
    Megaphone,
    SmilePlus,
    Download,
    Activity,
    GitMerge,
    Image,
    Database,
    BarChart2,
    VolumeX,
    BellRing,
    ImagePlus,
    TvMinimalPlay,
    Flame,
    Flag,
    Ban,
    ArrowLeft,
    Pause,
    RotateCcw,
    RotateCw,
    SkipBack,
    SkipForward,
    Volume1,
    Volume2,
    Captions,
    AudioLines,
    Settings,
    ListVideo,
    Bookmark,
    PictureInPicture,
    PictureInPicture2,
    RectangleHorizontal,
    Airplay,
    Maximize2,
    Minimize2,
    Keyboard,
    Minus,
    FastForward,
    Layers,
    Gauge,
    Maximize,
    Minimize,
    ListOrdered,
    Repeat,
    Library,
    LayoutGrid,
    Heart,
    CheckCircle,
    Timer,
    Square,
    ALargeSmall,
    User,
    CornerDownLeft,
}

impl IconName {
    /// Complete list of icons for design-system contract checks.
    pub const ALL: [IconName; 112] = [
        IconName::Home,
        IconName::Compass,
        IconName::MessageSquare,
        IconName::CircleAlert,
        IconName::Tv,
        IconName::Film,
        IconName::Radio,
        IconName::Hash,
        IconName::Play,
        IconName::Search,
        IconName::Send,
        IconName::Plus,
        IconName::RefreshCw,
        IconName::ExternalLink,
        IconName::Check,
        IconName::X,
        IconName::ChevronRight,
        IconName::ChevronLeft,
        IconName::ChevronDown,
        IconName::PanelLeft,
        IconName::PanelLeftOpen,
        IconName::PanelLeftClose,
        IconName::Sun,
        IconName::Moon,
        IconName::LogOut,
        IconName::Menu,
        IconName::Pin,
        IconName::Trash2,
        IconName::Pencil,
        IconName::CornerDownRight,
        IconName::ThumbsUp,
        IconName::ThumbsDown,
        IconName::Clock,
        IconName::Users,
        IconName::ShieldCheck,
        IconName::TriangleAlert,
        IconName::Info,
        IconName::Sparkles,
        IconName::Lock,
        IconName::Link,
        IconName::Unlink,
        IconName::Monitor,
        IconName::Smartphone,
        IconName::Laptop,
        IconName::Globe,
        IconName::Cast,
        IconName::HardDrive,
        IconName::SlidersHorizontal,
        IconName::Tag,
        IconName::Star,
        IconName::Calendar,
        IconName::Filter,
        IconName::ArrowUp,
        IconName::Eye,
        IconName::EyeOff,
        IconName::ArrowDown,
        IconName::MoreHorizontal,
        IconName::Bell,
        IconName::BookOpen,
        IconName::Copy,
        IconName::Megaphone,
        IconName::SmilePlus,
        IconName::Download,
        IconName::Activity,
        IconName::GitMerge,
        IconName::Image,
        IconName::Database,
        IconName::BarChart2,
        IconName::VolumeX,
        IconName::BellRing,
        IconName::ImagePlus,
        IconName::TvMinimalPlay,
        IconName::Flame,
        IconName::Flag,
        IconName::Ban,
        IconName::ArrowLeft,
        IconName::Pause,
        IconName::RotateCcw,
        IconName::RotateCw,
        IconName::SkipBack,
        IconName::SkipForward,
        IconName::Volume1,
        IconName::Volume2,
        IconName::Captions,
        IconName::AudioLines,
        IconName::Settings,
        IconName::ListVideo,
        IconName::Bookmark,
        IconName::PictureInPicture,
        IconName::PictureInPicture2,
        IconName::RectangleHorizontal,
        IconName::Airplay,
        IconName::Maximize2,
        IconName::Minimize2,
        IconName::Keyboard,
        IconName::Minus,
        IconName::FastForward,
        IconName::Layers,
        IconName::Gauge,
        IconName::Maximize,
        IconName::Minimize,
        IconName::ListOrdered,
        IconName::Repeat,
        IconName::Library,
        IconName::LayoutGrid,
        IconName::Heart,
        IconName::CheckCircle,
        IconName::Timer,
        IconName::Square,
        IconName::ALargeSmall,
        IconName::User,
        IconName::CornerDownLeft,
    ];

    /// SVG path geometry on a 24×24 viewBox.
    pub fn paths(self) -> &'static [&'static str] {
        match self {
            IconName::Home => &[
                "M15 21v-8a1 1 0 0 0-1-1h-4a1 1 0 0 0-1 1v8",
                "M3 10a2 2 0 0 1 .709-1.528l7-5.999a2 2 0 0 1 2.582 0l7 5.999A2 2 0 0 1 21 10v9a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z",
            ],
            IconName::Compass => &[
                "M2 12a10 10 0 1 0 20 0a10 10 0 1 0-20 0",
                "m16.24 7.76-1.804 5.411a2 2 0 0 1-1.265 1.265L7.76 16.24l1.804-5.411a2 2 0 0 1 1.265-1.265z",
            ],
            IconName::MessageSquare => &[
                "M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z",
            ],
            IconName::CircleAlert => &[
                "M2 12a10 10 0 1 0 20 0a10 10 0 1 0-20 0",
                "M12 8v4",
                "M12 16h.01",
            ],
            IconName::Tv => &[
                "M4 7h16a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V9a2 2 0 0 1 2-2z",
                "m17 2-5 5-5-5",
            ],
            IconName::Film => &[
                "M5 3h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z",
                "M7 3v18",
                "M17 3v18",
                "M3 7.5h4",
                "M3 12h18",
                "M3 16.5h4",
                "M17 7.5h4",
                "M17 16.5h4",
            ],
            IconName::Radio => &[
                "M4.9 19.1C1 15.2 1 8.8 4.9 4.9",
                "M7.8 16.2c-2.3-2.3-2.3-6.1 0-8.5",
                "M10 12a2 2 0 1 0 4 0a2 2 0 1 0-4 0",
                "M16.2 7.8c2.3 2.3 2.3 6.1 0 8.5",
                "M19.1 4.9C23 8.8 23 15.1 19.1 19",
            ],
            IconName::Hash => &[
                "M4 9h16",
                "M4 15h16",
                "M10 3 8 21",
                "M16 3l-2 18",
            ],
            IconName::Play => &["M6 3l14 9-14 9V3z"],
            IconName::Search => &[
                "M3 11a8 8 0 1 0 16 0a8 8 0 1 0-16 0",
                "m21 21-4.3-4.3",
            ],
            IconName::Send => &["m22 2-7 20-4-9-9-4 20-7z"],
            IconName::Plus => &["M5 12h14", "M12 5v14"],
            IconName::RefreshCw => &[
                "M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8",
                "M21 3v5h-5",
                "M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16",
                "M8 16H3v5",
            ],
            IconName::ExternalLink => &[
                "M15 3h6v6",
                "M10 14 21 3",
                "M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6",
            ],
            IconName::Check => &["M20 6 9 17l-5-5"],
            IconName::X => &["M18 6 6 18", "m6 6 12 12"],
            IconName::ChevronRight => &["m9 18 6-6-6-6"],
            IconName::ChevronLeft => &["m15 18-6-6 6-6"],
            IconName::ChevronDown => &["m6 9 6 6 6-6"],
            IconName::PanelLeft => &[
                "M5 3h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z",
                "M9 3v18",
            ],
            IconName::PanelLeftOpen => &[
                "M5 3h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z",
                "M9 3v18",
                "m14 9 3 3-3 3",
            ],
            IconName::PanelLeftClose => &[
                "M5 3h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z",
                "M9 3v18",
                "m16 15-3-3 3-3",
            ],
            IconName::Sun => &[
                "M8 12a4 4 0 1 0 8 0a4 4 0 1 0-8 0",
                "M12 2v2",
                "M12 20v2",
                "m4.93 4.93 1.41 1.41",
                "m17.66 17.66 1.41 1.41",
                "M2 12h2",
                "M20 12h2",
                "m6.34 17.66-1.41 1.41",
                "m19.07 4.93-1.41 1.41",
            ],
            IconName::Moon => &["M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z"],
            IconName::LogOut => &[
                "M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4",
                "m16 17 5-5-5-5",
                "M21 12H9",
            ],
            IconName::Menu => &["M4 6h16", "M4 12h16", "M4 18h16"],
            IconName::Pin => &[
                "M12 17v5",
                "M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z",
            ],
            IconName::Trash2 => &[
                "M3 6h18",
                "M19 6v14c0 1-1 2-2 2H7c-1 0-2-1-2-2V6",
                "M8 6V4c0-1 1-2 2-2h4c1 0 2 1 2 2v2",
                "M10 11v6",
                "M14 11v6",
            ],
            IconName::Pencil => &[
                "M21.174 6.812a1 1 0 0 0-3.986-3.987L3.842 16.174a2 2 0 0 0-.5.83l-1.321 4.352a.5.5 0 0 0 .623.622l4.353-1.32a2 2 0 0 0 .83-.497z",
                "m15 5 4 4",
            ],
            IconName::CornerDownRight => &[
                "m15 10 5 5-5 5",
                "M4 4v7a4 4 0 0 0 4 4h12",
            ],
            IconName::ThumbsUp => &[
                "M7 10v12",
                "M15 5.88 14 10h5.83a2 2 0 0 1 1.92 2.56l-2.33 8A2 2 0 0 1 17.5 22H4a2 2 0 0 1-2-2v-8a2 2 0 0 1 2-2h2.76a2 2 0 0 0 1.79-1.11L12 2a3.13 3.13 0 0 1 3 3.88Z",
            ],
            IconName::ThumbsDown => &[
                "M17 14V2",
                "M9 18.12 10 14H4.17a2 2 0 0 1-1.92-2.56l2.33-8A2 2 0 0 1 6.5 2H20a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2h-2.76a2 2 0 0 0-1.79 1.11L12 22a3.13 3.13 0 0 1-3-3.88Z",
            ],
            IconName::Clock => &[
                "M2 12a10 10 0 1 0 20 0a10 10 0 1 0-20 0",
                "M12 6v6l4 2",
            ],
            IconName::Users => &[
                "M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2",
                "M5 7a4 4 0 1 0 8 0a4 4 0 1 0-8 0",
                "M22 21v-2a4 4 0 0 0-3-3.87",
                "M16 3.13a4 4 0 0 1 0 7.75",
            ],
            IconName::ShieldCheck => &[
                "M20 13c0 5-3.5 7.5-7.66 8.95a1 1 0 0 1-.67-.01C7.5 20.5 4 18 4 13V6a1 1 0 0 1 1-1c2 0 4.5-1.2 6.24-2.72a1.17 1.17 0 0 1 1.52 0C14.51 3.81 17 5 19 5a1 1 0 0 1 1 1z",
                "m9 12 2 2 4-4",
            ],
            IconName::TriangleAlert => &[
                "m21.73 18-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3",
                "M12 9v4",
                "M12 17h.01",
            ],
            IconName::Info => &[
                "M2 12a10 10 0 1 0 20 0a10 10 0 1 0-20 0",
                "M12 16v-4",
                "M12 8h.01",
            ],
            IconName::Sparkles => &[
                "M9.937 15.5A2 2 0 0 0 8.5 14.063l-6.135-1.582a.5.5 0 0 1 0-.962L8.5 9.936A2 2 0 0 0 9.937 8.5l1.582-6.135a.5.5 0 0 1 .963 0L14.063 8.5A2 2 0 0 0 15.5 9.937l6.135 1.581a.5.5 0 0 1 0 .964L15.5 14.063a2 2 0 0 0-1.437 1.437l-1.582 6.135a.5.5 0 0 1-.963 0z",
                "M20 3v4",
                "M22 5h-4",
                "M4 17v2",
                "M5 18H3",
            ],
            IconName::Lock => &[
                "M5 11h14a2 2 0 0 1 2 2v7a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-7a2 2 0 0 1 2-2z",
                "M7 11V7a5 5 0 0 1 10 0v4",
            ],
            IconName::Link => &[
                "M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71",
                "M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71",
            ],
            IconName::Unlink => &[
                "m18.84 12.25 1.72-1.71h-.02a5.004 5.004 0 0 0-.12-7.07 5.006 5.006 0 0 0-6.95 0l-1.72 1.71",
                "m5.17 11.75-1.71 1.71a5.004 5.004 0 0 0 .12 7.07 5.006 5.006 0 0 0 6.95 0l1.71-1.71",
                "M8 2v3",
                "M2 8h3",
                "M16 19v3",
                "M19 16h3",
            ],
            IconName::Monitor => &[
                "M4 3h16a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z",
                "M8 21h8",
                "M12 17v4",
            ],
            IconName::Smartphone => &[
                "M7 2h10a2 2 0 0 1 2 2v16a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2z",
                "M12 18h.01",
            ],
            IconName::Laptop => &[
                "M20 16V7a2 2 0 0 0-2-2H6a2 2 0 0 0-2 2v9m16 0H4m16 0 1.28 2.55a1 1 0 0 1-.9 1.45H3.62a1 1 0 0 1-.9-1.45L4 16",
            ],
            IconName::Globe => &[
                "M2 12a10 10 0 1 0 20 0a10 10 0 1 0-20 0",
                "M2 12h20",
                "M12 2a15.3 15.3 0 0 1 4 10 15.3 15.3 0 0 1-4 10 15.3 15.3 0 0 1-4-10 15.3 15.3 0 0 1 4-10z",
            ],
            IconName::Cast => &[
                "M2 8V6a2 2 0 0 1 2-2h16a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2h-6",
                "M2 12a9 9 0 0 1 8 8",
                "M2 16a5 5 0 0 1 4 4",
                "M2 20h.01",
            ],
            IconName::HardDrive => &[
                "M22 12H2",
                "M5.45 5.11 2 12v6a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2v-6l-3.45-6.89A2 2 0 0 0 16.76 4H7.24a2 2 0 0 0-1.79 1.11z",
                "M6 16h.01",
                "M10 16h.01",
            ],
            IconName::SlidersHorizontal => &[
                "M20 7h-9",
                "M14 17H5",
                "M14 17a3 3 0 1 0 6 0a3 3 0 1 0-6 0",
                "M4 7a3 3 0 1 0 6 0a3 3 0 1 0-6 0",
            ],
            IconName::Tag => &[
                "M12.586 2.586A2 2 0 0 0 11.172 2H4a2 2 0 0 0-2 2v7.172a2 2 0 0 0 .586 1.414l8.704 8.704a2.426 2.426 0 0 0 3.42 0l6.58-6.58a2.426 2.426 0 0 0 0-3.42z",
                "M7 7.5a.5.5 0 1 0 1 0a.5.5 0 1 0-1 0",
            ],
            IconName::Star => &[
                "M11.525 2.295a.53.53 0 0 1 .95 0l2.31 4.679a2.123 2.123 0 0 0 1.595 1.16l5.166.756a.53.53 0 0 1 .294.904l-3.736 3.638a2.123 2.123 0 0 0-.611 1.878l.882 5.14a.53.53 0 0 1-.771.56l-4.618-2.428a2.122 2.122 0 0 0-1.973 0L6.396 21.01a.53.53 0 0 1-.77-.56l.881-5.139a2.122 2.122 0 0 0-.611-1.879L2.16 9.795a.53.53 0 0 1 .294-.906l5.165-.755a2.122 2.122 0 0 0 1.597-1.16z",
            ],
            IconName::Calendar => &[
                "M8 2v4",
                "M16 2v4",
                "M5 4h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2z",
                "M3 10h18",
            ],
            IconName::Filter => &["M22 3H2l8 9.46V19l4 2v-8.54L22 3z"],
            IconName::ArrowUp => &["m5 12 7-7 7 7", "M12 19V5"],
            IconName::Eye => &[
                "M2.062 12.348a1 1 0 0 1 0-.696 10.75 10.75 0 0 1 19.876 0 1 1 0 0 1 0 .696 10.75 10.75 0 0 1-19.876 0",
                "M9 12a3 3 0 1 0 6 0a3 3 0 1 0-6 0",
            ],
            IconName::EyeOff => &[
                "M10.733 5.076a10.744 10.744 0 0 1 11.205 6.575 1 1 0 0 1 0 .696 10.747 10.747 0 0 1-1.444 2.49",
                "M14.084 14.158a3 3 0 0 1-4.242-4.242",
                "M17.479 17.499a10.75 10.75 0 0 1-15.417-5.151 1 1 0 0 1 0-.696 10.75 10.75 0 0 1 4.446-5.143",
                "m2 2 20 20",
            ],
            IconName::ArrowDown => &["M12 5v14", "m19 12-7 7-7-7"],
            IconName::MoreHorizontal => &[
                "M11 12a1 1 0 1 0 2 0a1 1 0 1 0-2 0",
                "M18 12a1 1 0 1 0 2 0a1 1 0 1 0-2 0",
                "M4 12a1 1 0 1 0 2 0a1 1 0 1 0-2 0",
            ],
            IconName::Bell => &[
                "M10.268 21a2 2 0 0 0 3.464 0",
                "M3.262 15.326A1 1 0 0 0 4 17h16a1 1 0 0 0 .74-1.673C19.41 13.956 18 12.499 18 8A6 6 0 0 0 6 8c0 4.499-1.411 5.956-2.738 7.326",
            ],
            IconName::BookOpen => &[
                "M12 7v14",
                "M3 18a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h5a4 4 0 0 1 4 4 4 4 0 0 1 4-4h5a1 1 0 0 1 1 1v13a1 1 0 0 1-1 1h-6a3 3 0 0 0-3 3 3 3 0 0 0-3-3z",
            ],
            IconName::Copy => &[
                "M10 8h10a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H10a2 2 0 0 1-2-2V10a2 2 0 0 1 2-2z",
                "M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2",
            ],
            IconName::Megaphone => &[
                "m3 11 18-5v12L3 14v-3z",
                "M11.6 16.8a3 3 0 1 1-5.8-1.6",
            ],
            IconName::SmilePlus => &[
                "M22 11v1a10 10 0 1 1-9-10",
                "M8 14s1.5 2 4 2 4-2 4-2",
                "M9 9h.01",
                "M15 9h.01",
                "M16 5h6",
                "M19 2v6",
            ],
            IconName::Download => &[
                "M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4",
                "m7 10 5 5 5-5",
                "M12 15V3",
            ],
            IconName::Activity => &[
                "M22 12h-2.48a2 2 0 0 0-1.93 1.46l-2.35 8.36a.25.25 0 0 1-.48 0L9.24 2.18a.25.25 0 0 0-.48 0l-2.35 8.36A2 2 0 0 1 4.49 12H2",
            ],
            IconName::GitMerge => &[
                "M18 18a3 3 0 1 0 0-6 3 3 0 0 0 0 6z",
                "M6 9a3 3 0 1 0 0-6 3 3 0 0 0 0 6z",
                "M6 21V9a9 9 0 0 0 9 9",
            ],
            IconName::Image => &[
                "M5 3h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z",
                "M9 9m-2 0a2 2 0 1 0 4 0a2 2 0 1 0 -4 0",
                "m21 15-3.086-3.086a2 2 0 0 0-2.828 0L6 21",
            ],
            IconName::Database => &[
                "M12 3a9 3 0 1 0 0 6 9 3 0 1 0 0-6z",
                "M3 5v14a9 3 0 0 0 18 0V5",
                "M3 12a9 3 0 0 0 18 0",
            ],
            IconName::BarChart2 => &[
                "M18 20V10",
                "M12 20V4",
                "M6 20v-6",
            ],
            IconName::VolumeX => &[
                "M11 4.702a.705.705 0 0 0-1.203-.498L6.413 7.587A1.4 1.4 0 0 1 5.416 8H3a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2.416a1.4 1.4 0 0 1 .997.413l3.383 3.384A.705.705 0 0 0 11 19.298z",
                "m22 9-6 6",
                "m16 9 6 6",
            ],
            IconName::BellRing => &[
                "M10.268 21a2 2 0 0 0 3.464 0",
                "M22 8c0-2.3-.8-4.3-2-6",
                "M4 2C2.8 3.7 2 5.7 2 8",
                "M3.262 15.326A1 1 0 0 0 4 17h16a1 1 0 0 0 .74-1.673C19.41 13.956 18 12.499 18 8A6 6 0 0 0 6 8c0 4.499-1.411 5.956-2.738 7.326",
            ],
            IconName::ImagePlus => &[
                "M16 5h6",
                "M19 2v6",
                "M21 11.5V19a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h7.5",
                "m21 15-3.086-3.086a2 2 0 0 0-2.828 0L6 21",
                "M9 9m-2 0a2 2 0 1 0 4 0a2 2 0 1 0-4 0",
            ],
            IconName::TvMinimalPlay => &[
                "M10 7.75a.75.75 0 0 1 1.142-.638l3.664 2.249a.75.75 0 0 1 0 1.278l-3.664 2.25a.75.75 0 0 1-1.142-.64z",
                "M7 21h10",
                "M4 3h16a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z",
            ],
            IconName::Flame => &[
                "M8.5 14.5A2.5 2.5 0 0 0 11 12c0-1.38-.5-2-1-3-1.072-2.143-.224-4.054 2-6 .5 2.5 2 4.9 4 6.5 2 1.6 3 3.5 3 5.5a7 7 0 1 1-14 0c0-1.153.433-2.294 1-3a2.5 2.5 0 0 0 2.5 2.5z",
            ],
            IconName::Flag => &[
                "M4 15s1-1 4-1 5 2 8 2 4-1 4-1V3s-1 1-4 1-5-2-8-2-4 1-4 1z",
                "M4 22v-7",
            ],
            IconName::Ban => &[
                "M12 2a10 10 0 1 0 0 20 10 10 0 1 0 0-20z",
                "m4.9 4.9 14.2 14.2",
            ],
            IconName::ArrowLeft => &["m12 19-7-7 7-7", "M19 12H5"],
            IconName::Pause => &[
                "M7 4h2a1 1 0 0 1 1 1v14a1 1 0 0 1-1 1H7a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1z",
                "M15 4h2a1 1 0 0 1 1 1v14a1 1 0 0 1-1 1h-2a1 1 0 0 1-1-1V5a1 1 0 0 1 1-1z",
            ],
            IconName::RotateCcw => &[
                "M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8",
                "M3 3v5h5",
            ],
            IconName::RotateCw => &[
                "M21 12a9 9 0 1 1-9-9c2.52 0 4.93 1 6.74 2.74L21 8",
                "M21 3v5h-5",
            ],
            IconName::SkipBack => &["M19 20 9 12l10-8v16z", "M5 19V5"],
            IconName::SkipForward => &["M5 4l10 8-10 8V4z", "M19 5v14"],
            IconName::Volume1 => &[
                "M11 4.702a.705.705 0 0 0-1.203-.498L6.413 7.587A1.4 1.4 0 0 1 5.416 8H3a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2.416a1.4 1.4 0 0 1 .997.413l3.383 3.384A.705.705 0 0 0 11 19.298z",
                "M16 9a5 5 0 0 1 0 6",
            ],
            IconName::Volume2 => &[
                "M11 4.702a.705.705 0 0 0-1.203-.498L6.413 7.587A1.4 1.4 0 0 1 5.416 8H3a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2.416a1.4 1.4 0 0 1 .997.413l3.383 3.384A.705.705 0 0 0 11 19.298z",
                "M16 9a5 5 0 0 1 0 6",
                "M19.364 18.364a9 9 0 0 0 0-12.728",
            ],
            IconName::Captions => &[
                "M3 5h18a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H3a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2z",
                "M7 15h4M15 15h2M7 11h2M13 11h4",
            ],
            IconName::AudioLines => &[
                "M2 10v3",
                "M6 6v11",
                "M10 3v18",
                "M14 8v7",
                "M18 5v13",
                "M22 10v3",
            ],
            IconName::Settings => &[
                "M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z",
                "M12 9a3 3 0 1 0 0 6a3 3 0 1 0 0-6z",
            ],
            IconName::ListVideo => &[
                "M12 12H3",
                "M16 6H3",
                "M12 18H3",
                "m16 12 5 3-5 3v-6Z",
            ],
            IconName::Bookmark => &["m19 21-7-4-7 4V5a2 2 0 0 1 2-2h10a2 2 0 0 1 2 2v16z"],
            IconName::PictureInPicture => &[
                "M2 10h6V4",
                "m2 4 6 6",
                "M21 10V7a2 2 0 0 0-2-2h-7",
                "M3 14v2a2 2 0 0 0 2 2h3",
                "M13 14h8a1 1 0 0 1 1 1v5a1 1 0 0 1-1 1h-8a1 1 0 0 1-1-1v-5a1 1 0 0 1 1-1z",
            ],
            IconName::PictureInPicture2 => &[
                "M21 9V6a2 2 0 0 0-2-2H4a2 2 0 0 0-2 2v10c0 1.1.9 2 2 2h4",
                "M14 13h6a2 2 0 0 1 2 2v3a2 2 0 0 1-2 2h-6a2 2 0 0 1-2-2v-3a2 2 0 0 1 2-2z",
            ],
            IconName::RectangleHorizontal => &[
                "M4 6h16a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2z",
            ],
            IconName::Airplay => &[
                "M5 17H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h16a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2h-1",
                "m12 15 5 6H7Z",
            ],
            IconName::Maximize2 => &[
                "M15 3h6v6",
                "M9 21H3v-6",
                "M21 3l-7 7",
                "M3 21l7-7",
            ],
            IconName::Minimize2 => &[
                "M4 14h6v6",
                "M20 10h-6V4",
                "M14 10l7-7",
                "M3 21l7-7",
            ],
            IconName::Keyboard => &[
                "M10 8h.01",
                "M12 12h.01",
                "M14 8h.01",
                "M16 12h.01",
                "M18 8h.01",
                "M6 8h.01",
                "M7 16h10",
                "M8 12h.01",
                "M4 4h16a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2z",
            ],
            IconName::Minus => &["M5 12h14"],
            IconName::FastForward => &[
                "m13 19 9-7-9-7v14z",
                "m2 19 9-7-9-7v14z",
            ],
            IconName::Layers => &[
                "M12.83 2.18a2 2 0 0 0-1.66 0L2.6 6.08a1 1 0 0 0 0 1.83l8.58 3.91a2 2 0 0 0 1.66 0l8.58-3.9a1 1 0 0 0 0-1.83z",
                "M2 12a1 1 0 0 0 .58.91l8.6 3.91a2 2 0 0 0 1.65 0l8.58-3.9A1 1 0 0 0 22 12",
                "M2 17a1 1 0 0 0 .58.91l8.6 3.91a2 2 0 0 0 1.65 0l8.58-3.9A1 1 0 0 0 22 17",
            ],
            IconName::Gauge => &[
                "m12 14 4-4",
                "M3.34 19a10 10 0 1 1 17.32 0",
            ],
            IconName::Maximize => &[
                "M8 3H5a2 2 0 0 0-2 2v3",
                "M21 8V5a2 2 0 0 0-2-2h-3",
                "M3 16v3a2 2 0 0 0 2 2h3",
                "M16 21h3a2 2 0 0 0 2-2v-3",
            ],
            IconName::Minimize => &[
                "M8 3v3a2 2 0 0 1-2 2H3",
                "M21 8h-3a2 2 0 0 1-2-2V3",
                "M3 16h3a2 2 0 0 1 2 2v3",
                "M16 21v-3a2 2 0 0 1 2-2h3",
            ],
            IconName::ListOrdered => &[
                "M10 6h11",
                "M10 12h11",
                "M10 18h11",
                "M4 6h1v4",
                "M4 10h2",
                "M6 18H4c0-1 2-2 2-3s-1-1.5-2-1",
            ],
            IconName::Repeat => &[
                "m17 2 4 4-4 4",
                "M3 11v-1a4 4 0 0 1 4-4h14",
                "m7 22-4-4 4-4",
                "M21 13v1a4 4 0 0 1-4 4H3",
            ],
            IconName::Library => &[
                "m16 6 4 14",
                "M12 6v14",
                "M8 8v12",
                "M4 4v16",
            ],
            IconName::LayoutGrid => &[
                "M3 3h7v7H3z",
                "M14 3h7v7h-7z",
                "M14 14h7v7h-7z",
                "M3 14h7v7H3z",
            ],
            IconName::Heart => &[
                "M19 14c1.49-1.46 3-3.21 3-5.5A5.5 5.5 0 0 0 16.5 3c-1.76 0-3 .5-4.5 2-1.5-1.5-2.74-2-4.5-2A5.5 5.5 0 0 0 2 8.5c0 2.3 1.5 4.05 3 5.5l7 7Z",
            ],
            IconName::CheckCircle => &[
                "M21.801 10A10 10 0 1 1 17 3.335",
                "m9 11 3 3L22 4",
            ],
            IconName::Timer => &[
                "M10 2h4",
                "M12 14l3-3",
                "M12 6a8 8 0 1 0 0 16 8 8 0 0 0 0-16z",
            ],
            IconName::Square => &[
                "M5 3h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z",
            ],
            // Lucide a-large-small, redrawn to fill the box like the outline icons
            // beside it: a 17-unit capital (3.5-20.5) and a small "a" at its x-height.
            IconName::ALargeSmall => &[
                "M22.5 17h-6.5",
                "M16 20.5v-6a3.25 3.25 0 0 1 6.5 0v6",
                "M3.8 14.5h8.4",
                "m1.5 20.5 6.5-17 6.5 17",
            ],
            IconName::User => &[
                "M19 21v-2a4 4 0 0 0-4-4H9a4 4 0 0 0-4 4v2",
                "M8 7a4 4 0 1 0 8 0a4 4 0 1 0-8 0",
            ],
            IconName::CornerDownLeft => &["M20 4v7a4 4 0 0 1-4 4H4", "m9 10-5 5 5 5"],
        }
    }
    pub fn from_channel_icon_key(key: &str) -> Self {
        match key.trim() {
            "tv" => IconName::Tv,
            "film" => IconName::Film,
            "radio" => IconName::Radio,
            "hash" => IconName::Hash,
            "message-square" => IconName::MessageSquare,
            "play" => IconName::Play,
            "tv-minimal-play" => IconName::TvMinimalPlay,
            "sparkles" => IconName::Sparkles,
            "star" => IconName::Star,
            "flame" => IconName::Flame,
            "megaphone" => IconName::Megaphone,
            "calendar" => IconName::Calendar,
            "users" => IconName::Users,
            "globe" => IconName::Globe,
            "book-open" => IconName::BookOpen,
            "compass" => IconName::Compass,
            _ => IconName::Hash,
        }
    }
}

/// Decorative 24×24 stroke icon. Hidden from assistive technology so the parent
/// control carries its own accessible label.
#[component]
pub fn Icon(name: IconName, #[prop(optional, into)] class: String) -> impl IntoView {
    let class = if class.is_empty() {
        "af-icon".to_string()
    } else {
        format!("af-icon {class}")
    };
    view! {
        <svg
            class=class
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.75"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
            focusable="false"
        >
            {name.paths().iter().map(|d| view! { <path d=*d /> }).collect_view()}
        </svg>
    }
}

#[cfg(test)]
mod tests {
    use super::IconName;
    use mchub_models::CHANNEL_ICON_CHOICES;

    #[test]
    fn every_allowlisted_channel_icon_maps_to_valid_svg() {
        for (key, _) in CHANNEL_ICON_CHOICES {
            let icon = IconName::from_channel_icon_key(key);
            if key != "hash" {
                assert_ne!(
                    icon,
                    IconName::Hash,
                    "allowlisted channel icon key `{key}` fell back to Hash"
                );
            }
            assert!(!icon.paths().is_empty());
        }
    }

    #[test]
    fn all_icons_have_paths_and_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for icon in IconName::ALL {
            assert!(
                seen.insert(icon),
                "duplicate icon in IconName::ALL: {icon:?}"
            );
            assert!(!icon.paths().is_empty(), "empty paths for {icon:?}");
        }
    }
}
