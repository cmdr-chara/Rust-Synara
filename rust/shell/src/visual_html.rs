//! Document builder for HTML inline visuals: a faithful port of upstream
//! `buildInlineVisualDocument` (packages/shared/src/inlineVisual.ts). The
//! policy, theme, and bootstrap come before every byte of the agent's
//! document, so even a page opening with a script runs under the policy.
//!
//! The one deliberate adaptation: upstream posts bridge messages to
//! `window.parent` (the frame is a srcdoc iframe inside the app). The native
//! shell renders each visual in a standalone WKWebView, which has no parent,
//! so `post()` here forwards to wry's IPC channel (`window.ipc.postMessage`)
//! instead. The wire format is unchanged.

use gpui_kit::gpui;

/// Upstream INLINE_VISUAL_CONTENT_SECURITY_POLICY verbatim. Blocks every
/// remote fetch while allowing inline scripts, styles, and data: media.
pub const INLINE_VISUAL_CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; media-src data: blob:; connect-src 'none'; frame-src 'none'; child-src 'none'; worker-src 'none'; object-src 'none'; manifest-src 'none'; base-uri 'none'; form-action 'none'";

pub const INLINE_VISUAL_MIN_HEIGHT: f32 = 80.0;
pub const INLINE_VISUAL_MAX_HEIGHT: f32 = 1600.0;
pub const INLINE_VISUAL_DEFAULT_HEIGHT: f32 = 320.0;

pub fn clamp_inline_visual_height(height: f32) -> f32 {
    if !height.is_finite() {
        return INLINE_VISUAL_DEFAULT_HEIGHT;
    }
    height
        .round()
        .clamp(INLINE_VISUAL_MIN_HEIGHT, INLINE_VISUAL_MAX_HEIGHT)
}

// Upstream BASE_CSS verbatim: plain elements read like the app, everything in
// :where() so the page's own rules always win.
const BASE_CSS: &str = ":root{--chart-accent:var(--info);--series-1:var(--chart-accent);--chart-muted:color-mix(in srgb,var(--foreground) 18%,var(--background));--chart-grid:color-mix(in srgb,var(--foreground) 8%,transparent);--rule:color-mix(in srgb,var(--foreground) 11%,transparent);--surface:color-mix(in srgb,var(--foreground) 3%,var(--background));--control-height:2.15em}html{color:var(--foreground);font-family:var(--font-sans);font-size:var(--font-size);line-height:1.5;-webkit-font-smoothing:antialiased;-webkit-text-size-adjust:100%;scrollbar-width:none}html::-webkit-scrollbar{display:none}body{margin:0}code,kbd,pre,samp{font-family:var(--font-mono)}:where(h1,h2,h3,h4){margin:0 0 .5em;font-weight:600;line-height:1.3}:where(h1){font-size:1.3em}:where(h2){font-size:1.15em}:where(h3){font-size:1em}:where(h4){font-size:.85em;font-weight:500;color:var(--muted-foreground)}:where(p){margin:0 0 .75em}:where(p:last-child){margin-bottom:0}:where(small){font-size:.85em}:where(small,.muted){color:var(--muted-foreground)}:where(hr){border:0;border-top:1px solid var(--rule);margin:1em 0}:where(table){border-collapse:collapse;font-variant-numeric:tabular-nums}:where(th){font-size:.85em;font-weight:500;color:var(--muted-foreground);text-align:left}:where(th,td){padding:.45em 1.25em .45em 0;border-bottom:1px solid var(--rule)}:where(th:last-child,td:last-child){padding-right:0}:where(tbody tr:last-child>td){border-bottom:0}:where(.num){text-align:right;font-variant-numeric:tabular-nums;white-space:nowrap}:where(button,input,select,textarea){font:inherit;color:inherit}:where(button,select,input:not([type=checkbox],[type=radio],[type=range],[type=color])){box-sizing:border-box;min-height:var(--control-height);padding:0 .75em;border:1px solid var(--rule);border-radius:calc(var(--radius) - 2px);background:transparent}:where(button){display:inline-flex;align-items:center;justify-content:center;gap:.4em;font-weight:500;white-space:nowrap;cursor:pointer;transition:background-color .15s,border-color .15s}:where(button:hover){background:var(--secondary)}:where(button[aria-pressed=true]){background:var(--secondary);border-color:color-mix(in srgb,var(--foreground) 24%,transparent)}:where(button.primary){background:var(--primary);color:var(--primary-foreground);border-color:transparent}:where(button,input,select,textarea):where(:disabled){opacity:.5;cursor:default}:where(input[type=checkbox],input[type=radio],input[type=range],progress){accent-color:var(--chart-accent)}:where(label){display:inline-flex;align-items:center;gap:.5em}:where(.segmented){display:inline-flex;gap:2px;padding:2px;border-radius:calc(var(--radius) - 1px);background:var(--secondary)}:where(.segmented>button){min-height:calc(var(--control-height) - 4px);border-color:transparent;background:transparent;color:var(--muted-foreground)}:where(.segmented>button[aria-pressed=true]){background:var(--background);color:var(--foreground);border-color:var(--rule);box-shadow:0 1px 2px rgb(0 0 0/.06)}:where(.tag){display:inline-flex;align-items:center;gap:.3em;padding:.05em .55em;border-radius:999px;font-size:.85em;font-weight:500;white-space:nowrap;background:var(--secondary);color:var(--muted-foreground)}:where(.tag[data-tone=accent]){background:color-mix(in srgb,var(--chart-accent) 14%,transparent);color:color-mix(in srgb,var(--chart-accent) 80%,var(--foreground))}:where(.tag[data-tone=success]){background:color-mix(in srgb,var(--success) 14%,transparent);color:color-mix(in srgb,var(--success) 70%,var(--foreground))}:where(.tag[data-tone=warning]){background:color-mix(in srgb,var(--warning) 16%,transparent);color:color-mix(in srgb,var(--warning) 60%,var(--foreground))}:where(.tag[data-tone=danger]){background:color-mix(in srgb,var(--destructive) 14%,transparent);color:color-mix(in srgb,var(--destructive) 75%,var(--foreground))}:where(:focus-visible){outline:2px solid var(--ring);outline-offset:1px}@media (prefers-reduced-motion:reduce){*,*::before,*::after{animation-duration:.01ms!important;animation-iteration-count:1!important;transition-duration:.01ms!important;scroll-behavior:auto!important}}";

// WebRTC ICE bypasses connect-src: capabilities removed before untrusted
// markup. Upstream DISABLE_WEBRTC_SCRIPT verbatim.
const DISABLE_WEBRTC_SCRIPT: &str = r#"try{["RTCPeerConnection","webkitRTCPeerConnection","mozRTCPeerConnection","RTCIceGatherer","RTCIceTransport","RTCDtlsTransport","RTCRtpSender","RTCRtpReceiver","RTCSctpTransport","RTCQuicTransport"].forEach(function(name){Object.defineProperty(window,name,{value:undefined,writable:false,configurable:false});});}catch(error){window.stop();document.documentElement.replaceChildren();post({jsonrpc:"2.0",method:"synara/notifications/visual-stopped"});return;}"#;

// In-memory storage stand-in. Upstream MEMORY_STORAGE_SCRIPT verbatim.
const MEMORY_STORAGE_SCRIPT: &str = r#"function memoryStorage(){var items=new Map();return{get length(){return items.size;},key:function(index){var keys=Array.from(items.keys());return index>=0&&index<keys.length?keys[index]:null;},getItem:function(key){key=String(key);return items.has(key)?items.get(key):null;},setItem:function(key,value){items.set(String(key),String(value));},removeItem:function(key){items.delete(String(key));},clear:function(){items.clear();}};}["localStorage","sessionStorage"].forEach(function(name){try{window[name].getItem("");}catch(error){try{Object.defineProperty(window,name,{value:memoryStorage(),configurable:true});}catch(ignored){}}});"#;

// Upstream BOOTSTRAP_SCRIPT with exactly one change: post() forwards to
// wry's IPC bridge instead of window.parent.postMessage. Everything else —
// height reporting, link interception, scroll intent forwarding — verbatim.
fn bootstrap_script() -> String {
    let base_css_json = serde_json::to_string(BASE_CSS).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        r##"(function(){{
var style=document.getElementById("synara-visual-theme"),base={base_css_json},linkId=0;
function post(message){{try{{if(window.ipc&&window.ipc.postMessage)window.ipc.postMessage(JSON.stringify(message));}}catch(ignored){{}}}}
{DISABLE_WEBRTC_SCRIPT}
{MEMORY_STORAGE_SCRIPT}
document.addEventListener("click",function(event){{if(!event.isTrusted||event.defaultPrevented)return;var path=event.composedPath(),anchor=null;for(var i=0;i<path.length;i++){{var node=path[i];if(node&&node.matches&&node.matches("a[href]")){{anchor=node;break;}}}}if(!anchor)return;var href=anchor.getAttribute("href")||"";event.preventDefault();if(href.charAt(0)==="#"){{var target=href.length>1?document.getElementById(decodeURIComponent(href.slice(1))):null;if(target)target.scrollIntoView();return;}}var url;try{{url=new URL(href);}}catch(error){{return;}}if(url.protocol==="http:"||url.protocol==="https:")post({{jsonrpc:"2.0",id:"link-"+(++linkId),method:"ui/open-link",params:{{url:url.href}}}});}},true);
var lastHeight=-1;function reportSize(){{var root=document.documentElement,height=Math.ceil(root.scrollHeight>root.clientHeight?root.scrollHeight:root.getBoundingClientRect().height);if(height===lastHeight)return;lastHeight=height;post({{jsonrpc:"2.0",method:"ui/notifications/size-changed",params:{{height:height}}}});}}
if(window.ResizeObserver){{var observer=new ResizeObserver(reportSize);observer.observe(document.documentElement);document.addEventListener("DOMContentLoaded",function(){{if(document.body)observer.observe(document.body);}});}}
document.addEventListener("DOMContentLoaded",reportSize);window.addEventListener("load",reportSize);
var intentQueued=false,intentUpward=false;function scrollIntent(upward){{if(upward)intentUpward=true;if(intentQueued)return;intentQueued=true;requestAnimationFrame(function(){{var up=intentUpward;intentQueued=false;intentUpward=false;post({{jsonrpc:"2.0",method:"synara/notifications/scroll-intent",params:{{upward:up}}}});}});}}
window.addEventListener("wheel",function(event){{if(event.ctrlKey||event.deltaY===0)return;scrollIntent(event.deltaY<0);}},{{passive:true,capture:true}});
}})();"##
    )
}

fn theme_css(appearance_dark: bool, variables: &[(&str, String)]) -> String {
    let mut declarations = String::from("color-scheme:");
    declarations.push_str(if appearance_dark { "dark" } else { "light" });
    declarations.push(';');
    for (name, value) in variables {
        // Upstream VARIABLE_NAME_PATTERN: /^--[a-z0-9-]+$/
        if !name.starts_with("--")
            || !name[2..]
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            || name.len() <= 2
        {
            continue;
        }
        let clean: String = value
            .chars()
            .filter(|c| !matches!(c, ';' | '{' | '}' | '<' | '>'))
            .collect();
        declarations.push_str(name);
        declarations.push(':');
        declarations.push_str(&clean);
        declarations.push(';');
    }
    format!(":root{{{declarations}}}{BASE_CSS}")
}

/// Hsla to #rrggbb for the theme variables handed to the visual document.
fn hex(color: gpui::Hsla) -> String {
    let rgb: gpui::Rgba = color.into();
    let r = (rgb.r.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (rgb.g.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (rgb.b.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// Build the full visual document: policy, theme, and bootstrap ahead of
/// every byte of the agent's html. `theme` supplies the shell's palette.
pub fn build_inline_visual_document(
    html: &str,
    theme: &gpui_kit::component::Theme,
    dark: bool,
) -> String {
    let fg = hex(theme.foreground);
    let muted = hex(theme.muted_foreground);
    let accent = hex(theme.accent);
    let secondary = hex(theme.secondary);
    let variables: Vec<(&str, String)> = vec![
        ("--foreground", fg.clone()),
        ("--background", hex(theme.background)),
        ("--muted-foreground", muted),
        ("--font-sans", "-apple-system, BlinkMacSystemFont, 'Helvetica Neue', sans-serif".to_string()),
        ("--font-mono", "ui-monospace, 'SF Mono', Menlo, monospace".to_string()),
        ("--font-size", "13px".to_string()),
        ("--radius", "8px".to_string()),
        ("--info", accent.clone()),
        ("--success", hex(theme.success)),
        ("--warning", hex(theme.warning)),
        ("--destructive", hex(theme.danger)),
        ("--ring", accent.clone()),
        ("--primary", accent.clone()),
        ("--primary-foreground", hex(theme.background)),
        ("--secondary", secondary),
    ];
    let style = theme_css(dark, &variables);
    let bootstrap = bootstrap_script();
    let stripped = html
        .trim_start_matches('\u{feff}')
        .trim_start();
    let stripped = if stripped.len() >= 2 && stripped[..2.min(stripped.len())].eq_ignore_ascii_case("<!") {
        // Drop a leading <!doctype ...> the way upstream LEADING_DOCTYPE does.
        if let Some(end) = stripped.to_lowercase().find("<!doctype") {
            match stripped[end..].find('>') {
                Some(close) => &stripped[end + close + 1..],
                None => stripped,
            }
        } else {
            stripped
        }
    } else {
        stripped
    };
    format!(
        "<!doctype html><meta http-equiv=\"Content-Security-Policy\" content=\"{CSP}\"><meta http-equiv=\"x-dns-prefetch-control\" content=\"off\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\"><style id=\"synara-visual-theme\">{style}</style><script>{bootstrap}</script>{stripped}",
        CSP = INLINE_VISUAL_CONTENT_SECURITY_POLICY,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_puts_policy_before_agent_bytes() {
        let theme = gpui_kit::component::Theme::default();
        let doc = build_inline_visual_document("<script>alert(1)</script>", &theme, false);
        let csp_at = doc.find("Content-Security-Policy").unwrap();
        let agent_at = doc.find("alert(1)").unwrap();
        assert!(csp_at < agent_at);
        let boot_at = doc.find("size-changed").unwrap();
        assert!(boot_at < agent_at);
    }

    #[test]
    fn clamp_keeps_range() {
        assert_eq!(clamp_inline_visual_height(20.0), 80.0);
        assert_eq!(clamp_inline_visual_height(320.0), 320.0);
        assert_eq!(clamp_inline_visual_height(5000.0), 1600.0);
    }
}
