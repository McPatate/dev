//! Embedded web app served by `dev-daemon`'s remote listener.

pub const INDEX_HTML: &str = include_str!("pwa/index.html");
pub const APP_CSS: &str = include_str!("pwa/app.css");
pub const APP_JS: &str = include_str!("pwa/app.js");

pub const TERMINAL: &str = include_str!("pwa/terminal.mjs");
pub const XTERM: &str = concat!(
    "/*\n",
    include_str!("pwa/xterm/LICENSE"),
    "*/\n",
    include_str!("pwa/xterm/xterm.mjs")
);
pub const FIT: &str = concat!(
    "/*\n",
    include_str!("pwa/xterm/LICENSE-fit"),
    "*/\n",
    include_str!("pwa/xterm/addon-fit.mjs")
);
pub const XTERM_CSS: &str = include_str!("pwa/xterm/xterm.css");

pub const MANIFEST_JSON: &str = r##"{
  "name": "dev · Remote Control",
  "short_name": "dev",
  "description": "Remote control, session steering, permissions, and diff review for dev-daemon",
  "start_url": "/",
  "display": "standalone",
  "background_color": "#191827",
  "theme_color": "#191827",
  "icons": [
    {
      "src": "/icon.svg",
      "sizes": "any",
      "type": "image/svg+xml",
      "purpose": "any maskable"
    }
  ]
}
"##;

pub const ICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 128 128">
  <rect width="128" height="128" rx="26" fill="#191827"/>
  <rect x="10" y="10" width="108" height="108" rx="20" fill="#242237" stroke="#45405c" stroke-width="3"/>
  <path d="M36 44 L58 64 L36 84" fill="none" stroke="#c6b1ff" stroke-width="9" stroke-linecap="round" stroke-linejoin="round"/>
  <line x1="66" y1="84" x2="94" y2="84" stroke="#78e6c6" stroke-width="9" stroke-linecap="round"/>
</svg>
"##;

pub const SW_JS: &str = r#"self.addEventListener('install', () => self.skipWaiting());
self.addEventListener('activate', (e) => e.waitUntil(self.clients.claim()));
"#;
