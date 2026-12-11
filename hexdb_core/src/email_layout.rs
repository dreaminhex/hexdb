// HexDB Core Email layout: HexDB's branded HTML for every email it sends
//
// Email clients ignore most CSS: everything here is tables and inline styles, at most 640
// pixels wide, in system fonts. The logo is loaded from hexdb.app; clients that block remote
// images show "HexDB" in text instead. Every message also has a plain-text part.

/// HexDB's orange (the admin UI's primary), and its darker shade.
pub const BRAND: &str = "#f97316";
pub const BRAND_DARK: &str = "#c2410c";
const INK: &str = "#18181b";
const MUTED: &str = "#71717a";
const LINE: &str = "#e4e4e7";
const PAPER: &str = "#f4f4f5";
const FONT: &str = "-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,Helvetica,Arial,sans-serif";
const LOGO: &str = "https://hexdb.app/hexdb-logo.png";

/// Text made safe for HTML.
pub fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// How serious a banner is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tone {
    Good,
    Info,
    Warning,
    Danger,
}

impl Tone {
    fn colors(self) -> (&'static str, &'static str, &'static str) {
        // (background, border, text)
        match self {
            Tone::Good => ("#f0fdf4", "#16a34a", "#14532d"),
            Tone::Info => ("#fff7ed", BRAND, "#7c2d12"),
            Tone::Warning => ("#fffbeb", "#d97706", "#78350f"),
            Tone::Danger => ("#fef2f2", "#dc2626", "#7f1d1d"),
        }
    }

    /// The tone for a severity word (none, low, medium, high, critical, error).
    pub fn for_severity(severity: &str) -> Tone {
        match severity {
            "high" | "critical" | "error" => Tone::Danger,
            "medium" => Tone::Warning,
            "low" => Tone::Info,
            _ => Tone::Good,
        }
    }
}

/// A call-to-action button linking to `url` (HTML; bulletproof for Outlook too).
pub fn button(label: &str, url: &str) -> String {
    format!(
        r#"<table role="presentation" cellpadding="0" cellspacing="0" style="border-collapse:separate;margin:4px 0 20px 0"><tr><td align="center" bgcolor="{BRAND}" style="background:{BRAND};border-radius:6px"><a href="{url}" target="_blank" style="display:inline-block;padding:12px 22px;font-family:{FONT};font-size:15px;font-weight:700;color:#ffffff;text-decoration:none;border-radius:6px">{label}</a></td></tr></table>"#,
        url = esc(url),
        label = esc(label),
    )
}

/// A colored banner: a bold line, then more (HTML).
pub fn banner(tone: Tone, title: &str, body_html: &str) -> String {
    let (bg, border, ink) = tone.colors();
    format!(
        r#"<table role="presentation" width="100%" cellpadding="0" cellspacing="0" style="border-collapse:collapse;margin:0 0 20px 0"><tr><td style="background:{bg};border-left:4px solid {border};padding:14px 16px;font-family:{FONT};color:{ink};font-size:14px;line-height:1.5"><div style="font-weight:700;font-size:15px;margin:0 0 4px 0">{title}</div>{body_html}</td></tr></table>"#,
        title = esc(title),
    )
}

/// A section: a small uppercase heading over its content (HTML).
pub fn section(title: &str, body_html: &str) -> String {
    format!(
        r#"<div style="margin:0 0 24px 0"><div style="font-family:{FONT};font-size:12px;font-weight:700;letter-spacing:.06em;text-transform:uppercase;color:{BRAND_DARK};border-bottom:1px solid {LINE};padding:0 0 6px 0;margin:0 0 10px 0">{title}</div>{body_html}</div>"#,
        title = esc(title),
    )
}

/// A paragraph of plain text.
pub fn para(text: &str) -> String {
    format!(r#"<p style="font-family:{FONT};font-size:14px;line-height:1.55;color:{INK};margin:0 0 10px 0">{}</p>"#, esc(text).replace('\n', "<br>"))
}

/// Muted small text.
pub fn note(text: &str) -> String {
    format!(r#"<p style="font-family:{FONT};font-size:12px;line-height:1.5;color:{MUTED};margin:0 0 8px 0">{}</p>"#, esc(text))
}

/// A table: header cells, then rows of cells (each cell is HTML; escape text with `esc`).
pub fn table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let th: String = headers
        .iter()
        .map(|h| format!(r#"<th align="left" style="font-family:{FONT};font-size:11px;font-weight:600;color:{MUTED};text-transform:uppercase;letter-spacing:.04em;padding:6px 8px;border-bottom:1px solid {LINE}">{}</th>"#, esc(h)))
        .collect();
    let body: String = rows
        .iter()
        .map(|row| {
            let cells: String = row.iter().map(|c| format!(r#"<td valign="top" style="font-family:{FONT};font-size:13px;color:{INK};padding:6px 8px;border-bottom:1px solid {LINE}">{c}</td>"#)).collect();
            format!("<tr>{cells}</tr>")
        })
        .collect();
    format!(r#"<table role="presentation" width="100%" cellpadding="0" cellspacing="0" style="border-collapse:collapse;margin:0 0 6px 0"><tr>{th}</tr>{body}</table>"#)
}

/// A small colored label (HTML).
pub fn pill(tone: Tone, text: &str) -> String {
    let (bg, border, ink) = tone.colors();
    format!(r#"<span style="display:inline-block;background:{bg};border:1px solid {border};color:{ink};border-radius:9px;padding:0 7px;white-space:nowrap;font-size:11px;font-weight:600;line-height:17px">{}</span>"#, esc(text))
}

/// A big number with a label, for a row of figures.
pub fn figures(items: &[(&str, String, Tone)]) -> String {
    let cells: String = items
        .iter()
        .map(|(label, value, tone)| {
            let color = match tone {
                Tone::Danger => "#dc2626",
                Tone::Warning => "#d97706",
                _ => INK,
            };
            format!(
                r#"<td align="center" style="padding:10px 6px;border:1px solid {LINE};border-radius:6px;font-family:{FONT}"><div style="font-size:22px;font-weight:700;color:{color}">{}</div><div style="font-size:11px;color:{MUTED};text-transform:uppercase;letter-spacing:.04em">{}</div></td>"#,
                esc(value),
                esc(label)
            )
        })
        .collect::<Vec<_>>()
        .join(r#"<td width="8"></td>"#);
    format!(r#"<table role="presentation" width="100%" cellpadding="0" cellspacing="0" style="border-collapse:separate;margin:0 0 22px 0"><tr>{cells}</tr></table>"#)
}

/// A whole email: the brand bar and logo, the lattice and title, the content in a card,
/// and a footer. `preheader` is the line inboxes show next to the subject.
pub fn page(lattice: &str, title: &str, preheader: &str, content_html: &str) -> String {
    format!(
        r#"<!DOCTYPE html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><meta name="color-scheme" content="light"><title>{title}</title></head>
<body style="margin:0;padding:0;background:{PAPER}">
<div style="display:none;max-height:0;overflow:hidden;opacity:0">{preheader}</div>
<table role="presentation" width="100%" cellpadding="0" cellspacing="0" style="background:{PAPER}"><tr><td align="center" style="padding:24px 12px">
<table role="presentation" width="640" cellpadding="0" cellspacing="0" style="width:100%;max-width:640px;background:#ffffff;border:1px solid {LINE};border-radius:8px;border-collapse:separate;overflow:hidden">
<tr><td style="background:{BRAND};height:5px;line-height:5px;font-size:0">&nbsp;</td></tr>
<tr><td style="padding:22px 28px 6px 28px"><img src="{LOGO}" width="148" height="40" alt="HexDB" style="display:block;border:0;width:148px;height:auto;font-family:{FONT};font-size:22px;font-weight:800;color:{BRAND}"></td></tr>
<tr><td style="padding:6px 28px 4px 28px;font-family:{FONT}"><div style="font-size:12px;color:{MUTED}">Lattice <strong style="color:{INK}">{lattice}</strong></div><h1 style="font-size:20px;line-height:1.3;color:{INK};margin:6px 0 18px 0">{title}</h1></td></tr>
<tr><td style="padding:0 28px 18px 28px">{content_html}</td></tr>
<tr><td style="border-top:1px solid {LINE};padding:14px 28px;font-family:{FONT};font-size:11px;line-height:1.5;color:{MUTED}">Sent by HexDB for the lattice {lattice}. Administrators change who gets these emails in the admin UI's Configuration page.</td></tr>
</table></td></tr></table></body></html>"#,
        title = esc(title),
        preheader = esc(preheader),
        lattice = esc(lattice),
    )
}

/// Plain text as a branded email: paragraphs split on blank lines, lines kept.
pub fn from_text(lattice: &str, title: &str, text: &str) -> String {
    let paragraphs: String = text.split("\n\n").filter(|p| !p.trim().is_empty()).map(para).collect();
    page(lattice, title, text.lines().next().unwrap_or_default(), &paragraphs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_escape_and_brand() {
        let html = page("lab<1>", "Hello & goodbye", "pre", &section("Sign-ins", &table(&["Who"], &[vec![esc("<script>")]])));
        assert!(html.contains("lab&lt;1&gt;") && html.contains("Hello &amp; goodbye") && html.contains("&lt;script&gt;"));
        assert!(!html.contains("<script>"));
        assert!(html.contains(BRAND) && html.contains("hexdb-logo.png") && html.contains(r#"alt="HexDB""#));
        assert_eq!(Tone::for_severity("high"), Tone::Danger);
        let text = from_text("lab", "T", "First line\nsecond\n\nNext paragraph");
        assert!(text.contains("First line<br>second") && text.contains("Next paragraph"));
        let cta = button("Review <it>", "https://x.example/ui/reviews?id=1&a=2");
        assert!(cta.contains(r#"href="https://x.example/ui/reviews?id=1&amp;a=2""#) && cta.contains("Review &lt;it&gt;"));
    }
}
