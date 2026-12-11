//! Внутренние страницы `obsos://` — своя схема в реестре протоколов Servo
//! (как `data:` и `file:`), без сети:
//!
//! * `obsos://newtab` — новая вкладка: поиск, закладки плитками;
//! * `obsos://about` — о программе, авторство, честный список того, чего
//!   движок пока не умеет;
//! * `obsos://licenses` — `NOTICE.md` пакета;
//! * `obsos://view?path=…` — текст и Markdown с диска (Servo сам их не
//!   показывает: «Unknown content type»);
//! * `obsos://crashed?url=…&reason=…` — процесс страницы упал (вместо
//!   замёрзшей картинки);
//! * `obsos://unsupported?url=…&what=…` — страница требует того, чего нет в
//!   Servo: что именно, и кнопка «Открыть в Chromium».
//!
//! Ссылки `obsos://action/…` — команды оболочке (их перехватывает
//! `request_navigation`, страница никуда не уходит).

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use servo::protocol_handler::{
    DoneChannel, FetchContext, HttpStatus, ProtocolHandler, Request, ResourceFetchTiming, Response, ResponseBody,
};

/// Что страницам нужно знать об оболочке (обновляет главный поток).
#[derive(Clone, Default, PartialEq)]
pub struct PageData {
    pub bookmarks: Vec<(String, String)>,
    pub search_action: String,
    pub search_field: String,
    pub search_title: String,
    pub dark: bool,
    pub accent: String,
    pub accent2: String,
    pub chromium: bool,
    pub notice_path: String,
    /// Ключ команд страниц управления и цвета оболочки для них (`webui.rs`).
    pub token: String,
    pub theme_css: String,
}

pub type Shared = Arc<Mutex<PageData>>;

pub struct ObsosProtocol {
    pub data: Shared,
}

pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn query(url: &url::Url, key: &str) -> String {
    url.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned()).unwrap_or_default()
}

fn enc(text: &str) -> String {
    url::form_urlencoded::byte_serialize(text.as_bytes()).collect()
}

fn style(d: &PageData) -> String {
    let (bg, fg, card, border, dim) = if d.dark {
        ("#1c1d20", "#e6e7e9", "#292a2e", "#414247", ".66")
    } else {
        ("#f5f6f7", "#1d1f23", "#ffffff", "#d5d7dc", ".66")
    };
    format!(
        "body{{margin:0;font-family:sans-serif;background:{bg};color:{fg};min-height:100vh}}\
.wrap{{max-width:760px;margin:0 auto;padding:48px 28px 40px}}\
h1{{margin:0;font-size:42px;letter-spacing:2px}} h2{{margin:28px 0 10px;font-size:22px}}\
.sub{{margin:6px 0 24px;opacity:{dim};font-size:15px}}\
.card{{padding:16px 20px;border-radius:6px;background:{card};border:1px solid {border};line-height:1.55;margin:0 0 14px}}\
a{{color:{a2}}} code,pre{{font-family:monospace;background:rgba(127,127,127,.15);border-radius:6px}} code{{padding:1px 5px}} pre{{padding:12px;overflow:auto}}\
form{{display:flex;margin:0 0 28px}}\
input{{flex:1;font-size:16px;padding:10px 14px;border-radius:4px 0 0 4px;border:1px solid {border};background:{card};color:{fg}}}\
button,.btn{{font-size:15px;padding:10px 18px;border:0;border-radius:4px;background:{a1};color:#fff;text-decoration:none;display:inline-block;margin:6px 10px 0 0}}\
form button{{border-radius:0 4px 4px 0;margin:0}}\
.btn.plain{{background:{card};color:{fg};border:1px solid {border}}}\
.tiles{{display:flex;flex-wrap:wrap}}\
.tiles a{{display:block;width:150px;margin:0 14px 14px 0;padding:14px;border-radius:6px;background:{card};border:1px solid {border};color:{fg};text-decoration:none;overflow:hidden}}\
.tiles b{{display:block;font-size:17px;margin-bottom:6px;white-space:nowrap;overflow:hidden;text-overflow:ellipsis}}\
.tiles span{{font-size:12px;opacity:.7;white-space:nowrap;overflow:hidden;text-overflow:ellipsis;display:block}}\
.small{{font-size:13px;opacity:{dim}}} li{{margin:4px 0}}",
        a1 = d.accent,
        a2 = d.accent2,
    )
}

fn page(d: &PageData, title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=\"{}\"><head><meta charset=\"utf-8\"><title>{}</title><style>{}</style></head><body><div class=\"wrap\">{body}</div></body></html>",
        crate::i18n::code(),
        escape(title),
        style(d)
    )
}

fn limits() -> &'static str {
    crate::i18n::t(LIMITS, LIMITS_EN)
}

const LIMITS: &str = "<ul>\
<li><b>Потоковое видео</b> (YouTube и подобные) не работает: им нужны Media Source Extensions, которых в Servo нет \
(обычные ролики и звук играют в сборке Windows с GStreamer). \
OBSOS говорит об этом прямо на такой странице и предлагает открыть её в Chromium.</li>\
<li><b>WebGL</b> — только на Windows с видеокартой. Страницы на Windows рисует видеокарта (отключается в настройках), на платформе freeos — процессор (swgl).</li>\
<li><b>Расширения</b> — движок их не поддерживает; вместо них — пользовательские скрипты и стили \
(<code>~/.config/obsos/&lt;профиль&gt;/userscripts/*.js</code>, <code>*.css</code>).</li>\
<li><b>Подстановка паролей</b> работает через скрипт в странице (перехват отправки формы и заполнение полей) и для HTTP-входа; \
сайты со сложными формами на JavaScript могут её не заметить.</li>\
<li>Servo молод: возможны поломанная вёрстка, отсутствующие API и сайты, не принимающие его User-Agent. \
Для них — «Открыть в Chromium» в меню.</li></ul>";

const LIMITS_EN: &str = "<ul>\
<li><b>Streaming video</b> (YouTube and the like) doesn't work: it needs Media Source Extensions, which Servo doesn't have \
(regular videos and audio play in the Windows build with GStreamer). \
OBSOS says so right on such a page and offers to open it in Chromium.</li>\
<li><b>WebGL</b> works only on Windows with a graphics card. On Windows pages are drawn by the GPU (can be turned off in settings); on freeos, by the CPU (swgl).</li>\
<li><b>Extensions</b> aren't supported by the engine; use user scripts and styles instead \
(<code>~/.config/obsos/&lt;profile&gt;/userscripts/*.js</code>, <code>*.css</code>).</li>\
<li><b>Password autofill</b> works through a script in the page (it catches form submission and fills in fields) and for HTTP sign-in; \
sites with complex JavaScript forms may not notice it.</li>\
<li>Servo is young: expect broken layouts, missing APIs and sites that reject its User-Agent. \
For those, use “Open in Chromium” in the menu.</li></ul>";

/// Первый запуск: что это за браузер и что в нём попробовать.
fn demo(d: &PageData) -> String {
    let body = "<h1>OBSOS</h1><p class=\"sub\">Браузер на движке Servo. Ранняя версия — добро пожаловать.</p>\
<div class=\"card\"><b>Живая графика (WebGL)</b><br>\
<canvas id=\"gl\" width=\"700\" height=\"220\" style=\"width:100%;margin-top:10px;border-radius:6px\"></canvas>\
<span id=\"nogl\" class=\"small\" hidden>WebGL здесь недоступен (рисование процессором).</span></div>\
<h2>Что попробовать</h2>\
<div class=\"tiles\">\
<a href=\"https://threejs.org/examples/#webgl_animation_keyframes\"><b>3D-сцена</b><span>threejs.org</span></a>\
<a href=\"https://ru.wikipedia.org/\"><b>Википедия</b><span>ru.wikipedia.org</span></a>\
<a href=\"https://servo.org/\"><b>Движок Servo</b><span>servo.org</span></a>\
<a href=\"https://github.com/anomal3/OBSOS\"><b>Исходники</b><span>github.com</span></a>\
</div>\
<div class=\"card\"><b>Полезные клавиши</b><ul>\
<li><code>Ctrl+T</code> — новая вкладка, <code>Ctrl+W</code> — закрыть</li>\
<li>Вкладку можно вытянуть мышью в отдельное окно и вернуть обратно</li>\
<li><code>Ctrl</code> и колесо мыши — масштаб страницы</li>\
<li><code>F12</code> — инструменты разработчика</li></ul></div>\
<div class=\"card\"><b>Чего пока нет:</b> потокового видео (YouTube), расширений; звонки в разработке. \
Движок молодой — часть сайтов выглядит не так, как в Chrome и Firefox.</div>\
<a class=\"btn\" href=\"obsos://newtab\">Начать</a><a class=\"btn plain\" href=\"obsos://about\">О программе</a>";
    let body_en = "<h1>OBSOS</h1><p class=\"sub\">A browser built on the Servo engine. Early version — welcome.</p>\
<div class=\"card\"><b>Live graphics (WebGL)</b><br>\
<canvas id=\"gl\" width=\"700\" height=\"220\" style=\"width:100%;margin-top:10px;border-radius:6px\"></canvas>\
<span id=\"nogl\" class=\"small\" hidden>WebGL isn't available here (CPU rendering).</span></div>\
<h2>Things to try</h2>\
<div class=\"tiles\">\
<a href=\"https://threejs.org/examples/#webgl_animation_keyframes\"><b>3D scene</b><span>threejs.org</span></a>\
<a href=\"https://en.wikipedia.org/\"><b>Wikipedia</b><span>en.wikipedia.org</span></a>\
<a href=\"https://servo.org/\"><b>Servo engine</b><span>servo.org</span></a>\
<a href=\"https://github.com/anomal3/OBSOS\"><b>Source code</b><span>github.com</span></a>\
</div>\
<div class=\"card\"><b>Handy shortcuts</b><ul>\
<li><code>Ctrl+T</code> — new tab, <code>Ctrl+W</code> — close it</li>\
<li>Drag a tab out with the mouse to make a separate window, and drag it back</li>\
<li><code>Ctrl</code> + mouse wheel — page zoom</li>\
<li><code>F12</code> — developer tools</li></ul></div>\
<div class=\"card\"><b>Not there yet:</b> streaming video (YouTube), extensions; calls are in progress. \
The engine is young — some sites look different than in Chrome and Firefox.</div>\
<a class=\"btn\" href=\"obsos://newtab\">Get started</a><a class=\"btn plain\" href=\"obsos://about\">About</a>";
    let script = "<script>(function(){var c=document.getElementById('gl'),g=c.getContext('webgl');\
if(!g){c.hidden=true;document.getElementById('nogl').hidden=false;return;}\
function sh(t,s){var o=g.createShader(t);g.shaderSource(o,s);g.compileShader(o);return o;}\
var p=g.createProgram();\
g.attachShader(p,sh(g.VERTEX_SHADER,'attribute vec2 a;void main(){gl_Position=vec4(a,0.,1.);}'));\
g.attachShader(p,sh(g.FRAGMENT_SHADER,'precision mediump float;uniform float t;void main(){vec2 u=gl_FragCoord.xy/vec2(700.,220.);\
float w=sin(u.x*7.+t)+sin(u.y*5.-t*1.3)+sin((u.x+u.y)*6.+t*.7);\
gl_FragColor=vec4(mix(vec3(.38,.27,.86),vec3(.10,.70,.66),.5+.18*w),1.);}'));\
g.linkProgram(p);g.useProgram(p);\
g.bindBuffer(g.ARRAY_BUFFER,g.createBuffer());\
g.bufferData(g.ARRAY_BUFFER,new Float32Array([-1,-1,3,-1,-1,3]),g.STATIC_DRAW);\
var a=g.getAttribLocation(p,'a');g.enableVertexAttribArray(a);g.vertexAttribPointer(a,2,g.FLOAT,false,0,0);\
var t=g.getUniformLocation(p,'t');\
(function frame(ms){g.uniform1f(t,(ms||0)/900);g.drawArrays(g.TRIANGLES,0,3);requestAnimationFrame(frame);})();})();</script>";
    let body = format!("{}{script}", crate::i18n::t(body, body_en));
    page(d, crate::i18n::t("Добро пожаловать в OBSOS", "Welcome to OBSOS"), &body)
}

fn newtab(d: &PageData) -> String {
    let mut tiles = String::new();
    let defaults = [
        ("https://servo.org/", "Servo"),
        (crate::i18n::t("https://ru.wikipedia.org/", "https://en.wikipedia.org/"), crate::i18n::t("Википедия", "Wikipedia")),
        ("https://github.com/", "GitHub"),
        ("https://www.openstreetmap.org/", crate::i18n::t("Карты", "Maps")),
        ("https://example.com/", "Example"),
    ];
    let marks: Vec<(String, String)> = if d.bookmarks.is_empty() {
        defaults.iter().map(|(u, t)| (u.to_string(), t.to_string())).collect()
    } else {
        d.bookmarks.iter().take(11).cloned().collect()
    };
    for (url, title) in &marks {
        let host = url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_else(|| url.clone());
        let title = if title.trim().is_empty() { host.clone() } else { title.clone() };
        tiles.push_str(&format!("<a href=\"{}\"><b>{}</b><span>{}</span></a>", escape(url), escape(&title), escape(&host)));
    }
    tiles.push_str(crate::i18n::t(
        "<a href=\"obsos://about\"><b>О программе</b><span>obsos://about</span></a>",
        "<a href=\"obsos://about\"><b>About</b><span>obsos://about</span></a>",
    ));
    let body = crate::tf!(
        "<h1>OBSOS</h1><p class=\"sub\">Open Browser for System Open Source</p>\
<p id=\"hello\" style=\"font-size:20px;margin:0 0 18px\">Привет!</p>\
<form action=\"{action}\" method=\"get\"><input name=\"{field}\" placeholder=\"Поиск: {engine}\" autofocus><button>Найти</button></form>\
<div class=\"tiles\">{tiles}</div>\
<p class=\"small\"><a href=\"obsos://about\">О программе</a> · <a href=\"obsos://licenses\">Лицензии</a></p>\
<script>var h=new Date().getHours();document.getElementById('hello').textContent=\
(h<5?'Доброй ночи':h<12?'Доброе утро':h<18?'Добрый день':'Добрый вечер')+'!';</script>",
        "<h1>OBSOS</h1><p class=\"sub\">Open Browser for System Open Source</p>\
<p id=\"hello\" style=\"font-size:20px;margin:0 0 18px\">Hello!</p>\
<form action=\"{action}\" method=\"get\"><input name=\"{field}\" placeholder=\"Search with {engine}\" autofocus><button>Search</button></form>\
<div class=\"tiles\">{tiles}</div>\
<p class=\"small\"><a href=\"obsos://about\">About</a> · <a href=\"obsos://licenses\">Licenses</a></p>\
<script>var h=new Date().getHours();document.getElementById('hello').textContent=\
(h<5?'Hello':h<12?'Good morning':h<18?'Good afternoon':'Good evening')+'!';</script>",
        action = escape(&d.search_action),
        field = escape(&d.search_field),
        engine = escape(&d.search_title),
    );
    page(d, crate::i18n::t("Новая вкладка", "New tab"), &body)
}

fn about(d: &PageData) -> String {
    let body = crate::tf!(
        "<h1>OBSOS</h1><p class=\"sub\">Open Browser for System Open Source · версия {}</p>\
<div class=\"card\"><b>Движок</b> — Servo {} (© The Servo Project Developers, <a href=\"https://servo.org\">servo.org</a>, MPL-2.0); \
JavaScript — SpiderMonkey, рисование — WebRender: видеокартой или swgl на процессоре (© Mozilla, MPL-2.0).<br>\
<b>Дизайн</b> — по мотивам Zervo, © Goddv, \
<a href=\"https://github.com/Goddv/Zervo\">github.com/Goddv/Zervo</a> (MPL-2.0).<br>\
Текст MPL-2.0 — <a href=\"https://mozilla.org/MPL/2.0/\">mozilla.org/MPL/2.0</a>; все компоненты — <a href=\"obsos://licenses\">лицензии</a>.</div>\
<h2>Синхронизация</h2><div class=\"card\">Закладки, история, оформление и пароли — в ваш репозиторий GitHub, GitLab или Bitbucket \
(каждая синхронизация — коммит, точки — теги, к ним можно откатиться) или на Яндекс Диск, Google Диск, WebDAV, в папку. \
Пароли шифруются на устройстве (Argon2id + XChaCha20-Poly1305): площадка видит только шифротекст.</div>\
<h2>Чего движок пока не умеет</h2><div class=\"card\">{limits}</div>",
        "<h1>OBSOS</h1><p class=\"sub\">Open Browser for System Open Source · version {}</p>\
<div class=\"card\"><b>Engine</b> — Servo {} (© The Servo Project Developers, <a href=\"https://servo.org\">servo.org</a>, MPL-2.0); \
JavaScript — SpiderMonkey, rendering — WebRender: on the GPU or with swgl on the CPU (© Mozilla, MPL-2.0).<br>\
<b>Design</b> — based on Zervo, © Goddv, \
<a href=\"https://github.com/Goddv/Zervo\">github.com/Goddv/Zervo</a> (MPL-2.0).<br>\
MPL-2.0 text — <a href=\"https://mozilla.org/MPL/2.0/\">mozilla.org/MPL/2.0</a>; all components — <a href=\"obsos://licenses\">licenses</a>.</div>\
<h2>Sync</h2><div class=\"card\">Bookmarks, history, themes and passwords go to your GitHub, GitLab or Bitbucket repository \
(every sync is a commit, restore points are tags you can roll back to) or to Yandex Disk, Google Drive, WebDAV or a folder. \
Passwords are encrypted on the device (Argon2id + XChaCha20-Poly1305): the service only sees ciphertext.</div>\
<h2>What the engine can't do yet</h2><div class=\"card\">{limits}</div>",
        env!("CARGO_PKG_VERSION"),
        env!("OBSOS_SERVO_VERSION"),
        limits = limits()
    );
    page(d, crate::i18n::t("О программе OBSOS", "About OBSOS"), &body)
}

/// Маленький Markdown: заголовки, списки, код, ссылки, жирный, абзацы.
pub fn markdown(text: &str) -> String {
    fn inline(line: &str) -> String {
        let escaped = escape(line);
        let mut out = String::new();
        let mut rest = escaped.as_str();
        while !rest.is_empty() {
            if let Some(code) = rest.strip_prefix('`') {
                if let Some(end) = code.find('`') {
                    out.push_str(&format!("<code>{}</code>", &code[..end]));
                    rest = &code[end + 1..];
                    continue;
                }
            }
            if let Some(bold) = rest.strip_prefix("**") {
                if let Some(end) = bold.find("**") {
                    out.push_str(&format!("<b>{}</b>", &bold[..end]));
                    rest = &bold[end + 2..];
                    continue;
                }
            }
            if let Some(link) = rest.strip_prefix('[') {
                if let Some(mid) = link.find("](") {
                    if let Some(end) = link[mid + 2..].find(')') {
                        let href = &link[mid + 2..mid + 2 + end];
                        out.push_str(&format!("<a href=\"{href}\">{}</a>", &link[..mid]));
                        rest = &link[mid + 3 + end..];
                        continue;
                    }
                }
            }
            if rest.starts_with("https://") || rest.starts_with("http://") {
                let end = rest.find(|c: char| c.is_whitespace() || c == ')' || c == ',' || c == ';').unwrap_or(rest.len());
                let href = rest[..end].trim_end_matches('.');
                out.push_str(&format!("<a href=\"{href}\">{href}</a>"));
                rest = &rest[href.len()..];
                continue;
            }
            let c = rest.chars().next().unwrap_or(' ');
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
        out
    }
    let mut out = String::new();
    let mut in_code = false;
    let mut list: Option<&str> = None;
    let mut para = String::new();
    let flush = |out: &mut String, para: &mut String| {
        if !para.trim().is_empty() {
            out.push_str(&format!("<p>{}</p>", inline(para.trim())));
        }
        para.clear();
    };
    // Таблица GitHub: подряд идущие строки `| … |`, вторая — `|---|---|`.
    let table = |out: &mut String, rows: &mut Vec<String>| {
        if rows.is_empty() {
            return;
        }
        let cells = |row: &str| -> Vec<String> {
            row.trim().trim_matches('|').split('|').map(|c| inline(c.trim())).collect()
        };
        let rule = |row: &str| row.trim().trim_matches('|').split('|').all(|c| {
            let c = c.trim();
            !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':')
        });
        out.push_str("<table style=\"border-collapse:collapse;margin:12px 0\">");
        let head = rows.len() > 1 && rule(&rows[1]);
        for (i, row) in rows.iter().enumerate() {
            if head && i == 1 {
                continue;
            }
            let tag = if head && i == 0 { "th" } else { "td" };
            out.push_str("<tr>");
            for c in cells(row) {
                out.push_str(&format!("<{tag} style=\"border:1px solid rgba(128,128,160,.35);padding:6px 10px;text-align:left;vertical-align:top\">{c}</{tag}>"));
            }
            out.push_str("</tr>");
        }
        out.push_str("</table>");
        rows.clear();
    };
    let mut rows: Vec<String> = Vec::new();
    for line in text.lines() {
        if !in_code && line.trim_start().starts_with('|') {
            flush(&mut out, &mut para);
            if let Some(old) = list.take() {
                out.push_str(&format!("</{old}>"));
            }
            rows.push(line.trim().to_string());
            continue;
        }
        table(&mut out, &mut rows);
        if line.trim_start().starts_with("```") {
            flush(&mut out, &mut para);
            out.push_str(if in_code { "</pre>" } else { "<pre>" });
            in_code = !in_code;
            continue;
        }
        if in_code {
            out.push_str(&escape(line));
            out.push('\n');
            continue;
        }
        let trimmed = line.trim();
        let item = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")).map(|t| ("ul", t)).or_else(|| {
            let digits = trimmed.find(". ").filter(|&i| i > 0 && trimmed[..i].chars().all(|c| c.is_ascii_digit()))?;
            Some(("ol", &trimmed[digits + 2..]))
        });
        if let Some((kind, body)) = item {
            flush(&mut out, &mut para);
            if list != Some(kind) {
                if let Some(old) = list {
                    out.push_str(&format!("</{old}>"));
                }
                out.push_str(&format!("<{kind}>"));
                list = Some(kind);
            }
            out.push_str(&format!("<li>{}</li>", inline(body)));
            continue;
        }
        if let Some(old) = list.take() {
            if trimmed.is_empty() || trimmed.starts_with('#') {
                out.push_str(&format!("</{old}>"));
            } else {
                list = Some(old);
                para.push_str(trimmed);
                para.push(' ');
                continue;
            }
        }
        if trimmed.is_empty() {
            flush(&mut out, &mut para);
        } else if let Some(level) = (1..=6).rev().find(|&n| trimmed.starts_with(&format!("{} ", "#".repeat(n)))) {
            flush(&mut out, &mut para);
            out.push_str(&format!("<h{level}>{}</h{level}>", inline(trimmed[level + 1..].trim())));
        } else {
            para.push_str(trimmed);
            para.push(' ');
        }
    }
    flush(&mut out, &mut para);
    table(&mut out, &mut rows);
    if let Some(old) = list {
        out.push_str(&format!("</{old}>"));
    }
    if in_code {
        out.push_str("</pre>");
    }
    out
}

/// Режим чтения: найти основной текст страницы (блок с наибольшим текстом
/// абзацев при малой доле ссылок), выбросить меню, рекламу, формы и
/// оформление сайта, показать статью спокойным шрифтом. Повторно — вернуть
/// страницу (перезагрузка).
pub const READER_SCRIPT: &str = r#"(function(){
if (window.__obsosReader) { location.reload(); return 'off'; }
var scored = [], best = null, bestScore = 0;
var nodes = document.querySelectorAll('article, main, [role=main], section, div, td');
for (var i = 0; i < nodes.length; i++) {
  var el = nodes[i], ps = el.querySelectorAll('p'), text = 0;
  for (var j = 0; j < ps.length; j++) text += ps[j].textContent.trim().length;
  if (text < 200) continue;
  var all = el.textContent.length || 1, links = 0, as = el.querySelectorAll('a');
  for (var k = 0; k < as.length; k++) links += as[k].textContent.length;
  var score = text * (1 - Math.min(0.9, links / all));
  if (el.tagName == 'ARTICLE' || el.getAttribute('role') == 'main' || el.tagName == 'MAIN') score *= 1.3;
  scored.push([el, score]);
  if (score > bestScore) { best = el; bestScore = score; }
}
// Предок лучшего блока набирает почти столько же — взять самый узкий блок,
// в котором почти весь текст.
for (var d = 0; best && d < scored.length; d++) {
  if (scored[d][0] !== best && best.contains(scored[d][0]) && scored[d][1] >= 0.85 * bestScore) best = scored[d][0];
}
if (!best) best = document.body;
var content = best.cloneNode(true);
var junk = content.querySelectorAll('script, style, noscript, iframe, nav, aside, form, button, input, select, textarea, footer, [role=navigation], [role=complementary], [aria-hidden=true]');
for (var m = 0; m < junk.length; m++) if (junk[m].parentNode) junk[m].parentNode.removeChild(junk[m]);
var every = content.querySelectorAll('*');
for (var n = 0; n < every.length; n++) {
  var a = every[n].attributes;
  for (var q = a.length - 1; q >= 0; q--) {
    var name = a[q].name;
    if (name == 'style' || name == 'class' || name == 'id' || name.indexOf('on') == 0 || name == 'width' || name == 'height') every[n].removeAttribute(name);
  }
}
var title = (document.querySelector('h1') || {}).textContent || document.title || '';
var sheets = document.querySelectorAll('link[rel=stylesheet], style');
for (var t = 0; t < sheets.length; t++) sheets[t].parentNode.removeChild(sheets[t]);
var style = document.createElement('style');
style.textContent = 'html{background:#f6f1e7}body{max-width:44em;margin:0 auto;padding:2.2em 1.4em 4em;font:19px/1.7 Georgia,"DejaVu Serif",serif;color:#2b2a27;background:#f6f1e7}' +
  'h1{font:700 1.9em/1.25 "DejaVu Sans",sans-serif;margin:.2em 0 .8em}h2,h3{font-family:"DejaVu Sans",sans-serif;line-height:1.3}' +
  'img,video,figure{max-width:100%;height:auto}figure{margin:1.2em 0}figcaption{font-size:.8em;color:#6b665d}' +
  'a{color:#1b5fae}pre,code{font-size:.85em;white-space:pre-wrap;background:#ece5d8;border-radius:4px;padding:.1em .3em}' +
  'blockquote{margin:1em 0;padding-left:1em;border-left:3px solid #c9bfae;color:#4d4a44}table{border-collapse:collapse}td,th{border:1px solid #d6cdbd;padding:.3em .5em}' +
  '.obsos-reader-src{font:13px sans-serif;color:#8a8478;margin-bottom:1.5em}';
document.head.appendChild(style);
var body = document.body;
while (body.firstChild) body.removeChild(body.firstChild);
var h = document.createElement('h1'); h.textContent = title.trim(); body.appendChild(h);
var src = document.createElement('div'); src.className = 'obsos-reader-src'; src.textContent = location.hostname + ' · режим чтения (ещё раз — выйти)'; body.appendChild(src);
var firstH1 = content.querySelector('h1'); if (firstH1 && firstH1.textContent.trim() == title.trim()) firstH1.parentNode.removeChild(firstH1);
body.appendChild(content);
body.removeAttribute('class'); body.removeAttribute('style'); document.documentElement.removeAttribute('class'); document.documentElement.removeAttribute('style');
window.__obsosReader = 1;
window.scrollTo(0, 0);
return 'on';
})()"#;

fn view_file(d: &PageData, path: &str) -> (u16, String) {
    let shown = escape(path);
    match std::fs::read(path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            let name = path.rsplit('/').next().unwrap_or(path);
            let body = if path.ends_with(".md") || path.ends_with(".markdown") {
                format!("<div class=\"card\">{}</div><p class=\"small\">{shown}</p>", markdown(&text))
            } else {
                format!("<p class=\"small\">{shown}</p><pre>{}</pre>", escape(&text))
            };
            (200, page(d, name, &body))
        }
        Err(e) => (
            404,
            page(
                d,
                crate::i18n::t("Файл не найден", "File not found"),
                &crate::tf!(
                    "<h1>Файл не открылся</h1><div class=\"card\">{shown}: {}</div>",
                    "<h1>Couldn't open the file</h1><div class=\"card\">{shown}: {}</div>",
                    escape(&e.to_string())
                ),
            ),
        ),
    }
}

fn chromium_button(d: &PageData, url: &str) -> String {
    if d.chromium {
        crate::tf!(
            "<a class=\"btn\" href=\"obsos://action/chromium?url={}\">Открыть в Chromium</a>",
            "<a class=\"btn\" href=\"obsos://action/chromium?url={}\">Open in Chromium</a>",
            enc(url)
        )
    } else {
        String::from(crate::i18n::t(
            "<span class=\"small\">Chromium не установлен — его можно поставить пакетом в «Пакетах».</span>",
            "<span class=\"small\">Chromium isn't installed — you can add it as a package in “Packages”.</span>",
        ))
    }
}

fn crashed(d: &PageData, url: &str, reason: &str) -> String {
    let body = crate::tf!(
        "<h1>Страница упала</h1><p class=\"sub\">{}</p><div class=\"card\">Движок Servo не справился с этой страницей и остановил её \
(вместо того чтобы показывать замёрзшую картинку). Причина: <code>{}</code></div>\
<a class=\"btn\" href=\"{}\">Открыть снова</a>{}<a class=\"btn plain\" href=\"obsos://newtab\">Новая вкладка</a>",
        "<h1>This page crashed</h1><p class=\"sub\">{}</p><div class=\"card\">The Servo engine couldn't handle this page and stopped it \
(instead of showing a frozen picture). Reason: <code>{}</code></div>\
<a class=\"btn\" href=\"{}\">Reload</a>{}<a class=\"btn plain\" href=\"obsos://newtab\">New tab</a>",
        escape(url),
        escape(if reason.is_empty() { crate::i18n::t("неизвестна", "unknown") } else { reason }),
        escape(url),
        chromium_button(d, url)
    );
    page(d, crate::i18n::t("Страница упала", "Page crashed"), &body)
}

fn unsupported(d: &PageData, url: &str, what: &str) -> String {
    let explain = match what {
        "MediaSource" => crate::i18n::t(
            "Сайт показывает видео через <b>Media Source Extensions</b> (потоковое видео: YouTube и подобные). В движке Servo этого пока нет — обычное и локальное видео играет, потоковое нет.",
            "The site plays video through <b>Media Source Extensions</b> (streaming video: YouTube and the like). The Servo engine doesn't support this yet — regular and local videos play, streaming doesn't.",
        ),
        "content-type" => crate::i18n::t("Servo не умеет показывать файлы этого типа.", "Servo can't display files of this type."),
        _ => crate::i18n::t("Странице нужно то, чего в движке Servo пока нет.", "This page needs something the Servo engine doesn't have yet."),
    };
    let body = crate::tf!(
        "<h1>Здесь Servo не справится</h1><p class=\"sub\">{}</p><div class=\"card\">{explain}<br><span class=\"small\">Не хватает: <code>{}</code></span></div>\
{}<a class=\"btn plain\" href=\"obsos://action/force?url={}\">Всё равно открыть здесь</a>",
        "<h1>Servo can't handle this page</h1><p class=\"sub\">{}</p><div class=\"card\">{explain}<br><span class=\"small\">Missing: <code>{}</code></span></div>\
{}<a class=\"btn plain\" href=\"obsos://action/force?url={}\">Open here anyway</a>",
        escape(url),
        escape(what),
        chromium_button(d, url),
        enc(url)
    );
    page(d, crate::i18n::t("Не поддерживается", "Not supported"), &body)
}

/// Страница для адреса `obsos://…`: (код, HTML).
pub fn render(d: &PageData, url: &url::Url) -> (u16, String) {
    match url.host_str().unwrap_or("") {
        "newtab" | "" => (200, newtab(d)),
        "demo" => (200, demo(d)),
        "about" => (200, about(d)),
        host @ ("settings" | "history" | "bookmarks" | "downloads") => (200, crate::webui::render(host, &d.token, &d.theme_css).unwrap_or_default()),
        "licenses" => view_file(d, &d.notice_path),
        "view" => view_file(d, &query(url, "path")),
        "crashed" => (200, crashed(d, &query(url, "url"), &query(url, "reason"))),
        "unsupported" => (200, unsupported(d, &query(url, "url"), &query(url, "what"))),
        other => (
            404,
            page(
                d,
                crate::i18n::t("Нет такой страницы", "Page not found"),
                &crate::tf!(
                    "<h1>Нет такой страницы</h1><div class=\"card\">obsos://{}</div>",
                    "<h1>Page not found</h1><div class=\"card\">obsos://{}</div>",
                    escape(other)
                ),
            ),
        ),
    }
}

impl ProtocolHandler for ObsosProtocol {
    fn load<'a>(
        &'a self,
        request: &'a mut Request,
        _done_chan: &mut DoneChannel,
        _context: &FetchContext,
    ) -> Pin<Box<dyn Future<Output = Response> + Send + 'a>> {
        let url = request.current_url();
        let parsed = url::Url::parse(url.as_str()).ok();
        let data = self.data.lock().map(|d| d.clone()).unwrap_or_default();
        let (code, html) = match parsed {
            Some(u) => render(&data, &u),
            None => (400, String::from("bad url")),
        };
        let mut response = Response::new(url, ResourceFetchTiming::new(request.timing_type()));
        *response.body.lock() = ResponseBody::Done(html.into_bytes());
        response.headers.insert(http::header::CONTENT_TYPE, http::HeaderValue::from_static("text/html; charset=utf-8"));
        response.status = if code == 200 { HttpStatus::default() } else { HttpStatus::new_raw(code, Vec::new()) };
        Box::pin(std::future::ready(response))
    }
}

/// Пути, которые Servo сам не покажет, — в `obsos://view`.
pub fn viewable_path(path: &str) -> bool {
    [".md", ".markdown", ".txt", ".log", ".json", ".toml", ".rs", ".c", ".h", ".py", ".sh", ".cfg", ".ini", ".csv"]
        .iter()
        .any(|ext| path.to_ascii_lowercase().ends_with(ext))
}

pub fn view_url(path: &str) -> url::Url {
    url::Url::parse(&format!("obsos://view?path={}", enc(path))).expect("view url")
}

pub fn crashed_url(url: &str, reason: &str) -> url::Url {
    url::Url::parse(&format!("obsos://crashed?url={}&reason={}", enc(url), enc(reason))).expect("crashed url")
}

pub fn unsupported_url(url: &str, what: &str) -> url::Url {
    url::Url::parse(&format!("obsos://unsupported?url={}&what={}", enc(url), enc(what))).expect("unsupported url")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_basics() {
        let html = markdown("# Title\n\nText **bold** `code` [link](https://a.b/).\n\n- one\n- two\n\n```\n<x>\n```\n");
        assert!(html.contains("<h1>Title</h1>"), "{html}");
        assert!(html.contains("<b>bold</b>") && html.contains("<code>code</code>"), "{html}");
        assert!(html.contains("<a href=\"https://a.b/\">link</a>"), "{html}");
        assert!(html.contains("<ul><li>one</li><li>two</li></ul>"), "{html}");
        assert!(html.contains("<pre>&lt;x&gt;\n</pre>"), "{html}");
    }

    #[test]
    fn markdown_table() {
        let html = markdown("Intro\n| A | B |\n|---|:-:|\n| 1 | **2** |\nAfter\n");
        assert!(html.contains("<p>Intro</p><table"), "{html}");
        assert!(html.contains(">A</th>") && html.contains(">B</th>"), "{html}");
        assert!(html.contains("><b>2</b></td>") && !html.contains("---"), "{html}");
        assert!(html.ends_with("</table><p>After</p>"), "{html}");
    }
}
