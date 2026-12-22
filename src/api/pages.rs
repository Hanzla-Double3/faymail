//! The public pages of hosted mode, complete in their HTML so that search
//! engines, link previews and assistants see what people see. The name, address
//! and plans come from this installation. Nothing may be indexed unless the
//! operator sets FAY_INDEX=on, and then only the pages listed here.
use super::*;
use axum::{
    extract::Request,
    http::{HeaderValue, Uri},
    middleware::Next,
};
use std::fmt::Write;

const SOURCE: &str = "https://github.com/Hanzla-Double3/faymail";

type Owner = (String, Option<String>);

/// What search engines may see, from the environment.
pub(super) struct Public {
    index: bool,
    /// The company behind the service: its name, and its address if it has one.
    owner: Option<Owner>,
    /// Where people ask for an account while sign-up is closed.
    support: Option<String>,
    /// A short local line for the home page.
    note: Option<String>,
}

impl Public {
    pub(super) fn configured(saas: bool) -> anyhow::Result<Self> {
        let get = |name| env::var(name).ok().filter(|v| !v.trim().is_empty());
        let index = match get("FAY_INDEX").as_deref() {
            None | Some("off") => false,
            Some("on") => true,
            Some(other) => anyhow::bail!("FAY_INDEX must be on or off, not {other}"),
        };
        anyhow::ensure!(
            saas || !index,
            "FAY_INDEX=on needs FAY_MODE=saas: a self-hosted server has no public pages"
        );
        let owner = match (get("FAY_OWNER_NAME"), get("FAY_OWNER_URL")) {
            (Some(name), url) => {
                anyhow::ensure!(
                    url.as_ref().is_none_or(|v| v.starts_with("https://")),
                    "FAY_OWNER_URL must use https"
                );
                Some((name, url))
            }
            (None, None) => None,
            (None, Some(_)) => anyhow::bail!("FAY_OWNER_URL needs FAY_OWNER_NAME"),
        };
        let support = get("FAY_SUPPORT_EMAIL").map(|v| v.trim().to_string());
        anyhow::ensure!(
            support.as_deref().is_none_or(crate::valid_address),
            "FAY_SUPPORT_EMAIL must be an email address"
        );
        let note = get("FAY_HOME_NOTE").map(|v| v.trim().to_string());
        anyhow::ensure!(
            note.as_ref().is_none_or(|v| v.chars().count() <= 160),
            "FAY_HOME_NOTE can have at most 160 characters"
        );
        Ok(Self {
            index,
            owner,
            support,
            note,
        })
    }
}

struct Page {
    path: &'static str,
    /// `{{name}}` stands for the product's name in all of these.
    title: &'static str,
    description: &'static str,
    image: &'static str,
    image_alt: &'static str,
    body: &'static str,
}

const PAGES: [Page; 4] = [
    Page {
        path: "/",
        title: "{{name}}: business email on your own domain",
        description: "Business email on your own domain for small teams and agencies. Mailboxes in the browser, several domains in one account, and an API for your software.",
        image: "/og-home.png",
        image_alt: "Business email on your own domain, beside an example inbox",
        body: include_str!("../../web/pages/home.html"),
    },
    Page {
        path: "/pricing",
        title: "{{name}} pricing: plans, storage and sending limits",
        description: "What {{name}} costs, what each plan includes, and how addresses, storage, sends and domains count toward the limits.",
        image: "/og-pricing.png",
        image_alt: "Plans and limits for email on your own domain",
        body: include_str!("../../web/pages/pricing.html"),
    },
    Page {
        path: "/docs",
        title: "{{name}} email API: send, schedule and receive mail",
        description: "Send, schedule and receive email over HTTPS with the {{name}} API. Short answers with curl examples, webhooks, MCP for AI assistants and the full reference.",
        image: "/og-docs.png",
        image_alt: "Send and receive email with an API, beside a curl example",
        body: include_str!("../../web/pages/docs.html"),
    },
    Page {
        path: "/self-hosting",
        title: "Self-host FayMail, the open source email server",
        description: "Run FayMail on your own Linux server for free under the MIT licence: what you need, how to install it, what it costs to run and what it does not do.",
        image: "/og-self-hosting.png",
        image_alt: "Run open source email on your own server, beside the install commands",
        body: include_str!("../../web/pages/self-hosting.html"),
    },
];

/// Files the public pages load, which may be fetched and shown too.
const ASSETS: [&str; 11] = [
    "/app.css",
    "/landing.js",
    "/icon.svg",
    "/apple-touch-icon.png",
    "/og-home.png",
    "/og-pricing.png",
    "/og-docs.png",
    "/og-self-hosting.png",
    "/robots.txt",
    "/sitemap.xml",
    "/llms.txt",
];

pub(super) fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// `{{key}}` markers in a template, filled in one pass: inserted text is
/// never searched for markers.
fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() * 2);
    let mut rest = template;
    while let Some((before, after)) = rest.split_once("{{") {
        out.push_str(before);
        let Some((key, tail)) = after.split_once("}}") else {
            out.push_str("{{");
            rest = after;
            continue;
        };
        let value = values.iter().find(|(name, _)| *name == key);
        debug_assert!(value.is_some(), "no value for {key}");
        out.push_str(value.map_or("", |(_, value)| value));
        rest = tail;
    }
    out.push_str(rest);
    out
}

fn storage(bytes: i64) -> String {
    let (value, unit) = match bytes as f64 / 1048576.0 {
        mb if mb >= 1024.0 => (mb / 1024.0, "GB"),
        mb => (mb, "MB"),
    };
    format!("{} {unit}", (value * 10.0).round() / 10.0)
}

fn thousands(n: i64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn many(n: i64, one: &str, more: &str) -> String {
    format!("{} {}", thousands(n), if n == 1 { one } else { more })
}

struct Plan {
    name: String,
    price: Option<String>,
    period: String,
    summary: String,
    features: Vec<String>,
    button: String,
    url: String,
    highlight: bool,
}

/// This installation's public facts, as `GET /v1/info` reports them.
struct Facts<'a> {
    name: &'a str,
    url: &'a str,
    open: bool,
    imap: &'a Value,
    trial_days: i64,
    /// Whether accounts can stay on a free allowance.
    free: bool,
    plans: Vec<Plan>,
    note: String,
    links: Vec<(String, String)>,
    owner: Option<&'a Owner>,
    support: Option<&'a str>,
    local: Option<&'a str>,
}

impl<'a> Facts<'a> {
    fn new(app: &'a App, info: &'a Value) -> Self {
        let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let mut plans: Vec<Plan> = info["plans"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| Plan {
                name: text(&p["name"]),
                price: Some(text(&p["price"])),
                period: text(&p["period"]),
                summary: text(&p["summary"]),
                features: p["features"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(text)
                    .collect(),
                button: text(&p["button"]),
                url: text(&p["url"]),
                highlight: p["highlight"] == true,
            })
            .collect();
        let trial_days = info["trial_days"].as_i64().unwrap_or(0);
        if plans.is_empty() {
            let allowance = |a: &Value| {
                let n = |key: &str| a[key].as_i64().unwrap_or(0);
                let mut list = vec![
                    many(n("mailboxes"), "mailbox", "mailboxes"),
                    format!("{} storage, shared", storage(n("quota_bytes"))),
                    format!(
                        "{} a day",
                        many(n("daily_recipients"), "recipient", "recipients")
                    ),
                    many(n("domains"), "domain", "domains"),
                ];
                if let Some(month) = a["monthly_recipients"].as_i64() {
                    list.push(format!(
                        "{} a month",
                        many(month, "recipient", "recipients")
                    ));
                }
                list
            };
            let card = |name: String, summary: &str, a: &Value, highlight| Plan {
                name,
                price: None,
                period: String::new(),
                summary: summary.into(),
                features: allowance(a),
                button: String::new(),
                url: String::new(),
                highlight,
            };
            if !info["trial"].is_null() {
                let after = match info["free"].is_null() {
                    true => "Then your account pauses until a plan is arranged.",
                    false => "Then the free allowance applies.",
                };
                plans.push(card(
                    format!("{trial_days}-day trial"),
                    after,
                    &info["trial"],
                    true,
                ));
            }
            if !info["free"].is_null() {
                plans.push(card(
                    "Free".into(),
                    "For as long as you like.",
                    &info["free"],
                    false,
                ));
            }
        }
        Self {
            name: &app.site.name,
            url: app.site.public_url.as_deref().unwrap_or_default(),
            open: info["signups_open"] == true,
            imap: &info["imap"],
            trial_days,
            free: !info["free"].is_null(),
            plans,
            note: text(&info["plans_note"]),
            links: info["legal_links"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|l| (text(&l["label"]), text(&l["url"])))
                .collect(),
            owner: app.site.public.owner.as_ref(),
            support: app.site.public.support.as_deref(),
            local: app.site.public.note.as_deref(),
        }
    }

    fn apps(&self) -> bool {
        !self.imap.is_null()
    }

    fn price(&self) -> String {
        let priced: Vec<String> = self
            .plans
            .iter()
            .filter_map(|p| {
                let price = p.price.as_ref().filter(|v| !v.is_empty())?;
                Some(format!(
                    "{} is {}",
                    p.name,
                    format!("{price} {}", p.period).trim()
                ))
            })
            .collect();
        let mut text = match (priced.is_empty(), self.plans.is_empty()) {
            (false, _) => format!("{}.", priced.join(", ")),
            (true, false) if self.trial_days > 0 => format!(
                "New accounts start with a free trial of {}.",
                many(self.trial_days, "day", "days")
            ),
            (true, false) if self.free => "There is a free allowance.".into(),
            (true, _) => "Prices are agreed with each customer.".into(),
        };
        if !self.note.is_empty() {
            write!(text, " {}", self.note).unwrap();
        }
        text
    }

    fn access(&self) -> String {
        if self.open {
            return "Anyone can open an account with an email address, and no card is needed to start.".into();
        }
        let ask = match self.support {
            Some(address) => format!(" To ask for one, write to {address}."),
            None => String::new(),
        };
        format!("Accounts are by invitation right now.{ask} People who have one can sign in.")
    }

    fn limits(&self) -> String {
        self.plans
            .iter()
            .filter(|p| !p.features.is_empty())
            .map(|p| format!("{}: {}.", p.name, p.features.join(", ")))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn what(&self) -> String {
        let apps = match self.apps() {
            true => " or in mail apps such as Outlook and Apple Mail",
            false => "",
        };
        format!(
            "{} is an email service for your own domain. People read and write mail in a browser{apps}, and software can send and receive through an API.",
            self.name
        )
    }

    /// Questions with answers that hold for this installation.
    fn questions(&self, page: &str) -> Vec<(String, String)> {
        let name = self.name;
        let mut list = Vec::new();
        let mut ask = |q: String, a: String| list.push((q, a));
        match page {
            "/" => {
                ask(format!("What is {name}?"), self.what());
                ask(
                    format!("Who is {name} for?"),
                    "Small teams that want addresses on their own domain, agencies that look after several clients' domains, and developers who need mailboxes with an API.".into(),
                );
                ask("How do I get an account?".into(), self.access());
                if self.apps() {
                    ask(
                        "Can I use Outlook, Apple Mail or my phone?".into(),
                        "Yes. Mail apps connect with IMAP to read and SMTP to send. An admin switches this on for each mailbox.".into(),
                    );
                }
                ask(
                    "Can one account hold several domains?".into(),
                    "Yes, up to the number of domains in the plan. Each domain is confirmed with a DNS record, and every mailbox is kept separate.".into(),
                );
                ask(
                    "Is there a spam filter?".into(),
                    "There is no content spam filter or virus scanner yet. Mail that fails the sender's published DMARC policy is refused when that policy asks for it.".into(),
                );
                ask(
                    "Can I run it on my own server?".into(),
                    "Yes. The software is FayMail, which is open source under the MIT licence and free to run yourself.".into(),
                );
            }
            "/pricing" => {
                ask(
                    "What counts as a send?".into(),
                    "Each recipient counts as one. A message to three people counts as three, whether it leaves from the browser, a mail app or the API.".into(),
                );
                ask(
                    "What counts as an address?".into(),
                    "A mailbox that receives mail. More names for the same mailbox, such as sales@ and help@, do not count as mailboxes.".into(),
                );
                ask(
                    "What counts toward storage?".into(),
                    "All mail kept in the account, with its attachments, shared by every mailbox. Deleting mail gives the space back.".into(),
                );
                ask(
                    "What happens at the sending limit?".into(),
                    "New messages are refused until the next day or month, counted in UTC. Nothing already accepted is lost, and receiving goes on.".into(),
                );
                ask(
                    "What happens when storage is full?".into(),
                    "Nothing you have is deleted. New mail is set aside for an admin to add once there is room, up to a limit, and after that senders are told to try again later.".into(),
                );
                ask("How do I get an account?".into(), self.access());
            }
            _ => (),
        }
        list
    }
}

fn cards(f: &Facts) -> String {
    if f.plans.is_empty() {
        return String::new();
    }
    let columns = match f.plans.len() {
        1 => "max-w-md",
        2 => "md:grid-cols-2",
        3 => "md:grid-cols-2 lg:grid-cols-3",
        _ => "md:grid-cols-2 lg:grid-cols-4",
    };
    let mut out = format!(r#"<div class="mt-10 grid gap-5 {columns}">"#);
    for p in &f.plans {
        let primary = if p.highlight { " plan-primary" } else { "" };
        write!(
            out,
            r#"<article class="plan flex flex-col{primary}"><h3 class="text-base">{}</h3>"#,
            escape(&p.name)
        )
        .unwrap();
        if let Some(price) = &p.price {
            write!(out, r#"<p class="mt-3 flex items-baseline gap-1.5"><span class="text-3xl font-semibold tracking-tight">{}</span> <span class="text-muted">{}</span></p>"#,
                escape(price), escape(&p.period)).unwrap();
        }
        if !p.summary.is_empty() {
            write!(
                out,
                r#"<p class="mt-2 text-muted">{}</p>"#,
                escape(&p.summary)
            )
            .unwrap();
        }
        out.push_str(r#"<ul class="mt-5 flex-1">"#);
        for feature in &p.features {
            write!(out, r#"<li class="flex gap-2.5 border-b border-line py-2.5 last:border-0"><span class="text-accent" aria-hidden="true">✓</span><span>{}</span></li>"#,
                escape(feature)).unwrap();
        }
        out.push_str("</ul>");
        // Nothing leads to sign-up or checkout while accounts are by invitation.
        if f.open && p.price.is_some() {
            let label = if p.button.is_empty() {
                "Get started"
            } else {
                &p.button
            };
            let url = if p.url.is_empty() { "/#signup" } else { &p.url };
            let kind = if p.highlight { " btn-primary" } else { "" };
            write!(
                out,
                r#"<a class="btn mt-6 w-full justify-center{kind}" href="{}">{}</a>"#,
                escape(url),
                escape(label)
            )
            .unwrap();
        }
        out.push_str("</article>");
    }
    out + "</div>"
}

fn access_block(f: &Facts) -> String {
    if !f.open {
        let ask = match f.support.map(escape) {
            Some(address) => format!(
                r#"To ask for an account, write to <a class="break-all" href="mailto:{address}">{address}</a>."#
            ),
            None => "New accounts are not open to everyone right now.".into(),
        };
        return format!(
            r#"<div class="notice mt-8 max-w-md"><p class="font-medium">Access is by invitation</p><p class="mt-1 text-muted">{ask} If you already have one, you can <a href="/app">sign in</a>.</p></div>"#
        );
    }
    let button = match f.trial_days {
        0 => "Create account",
        _ => "Start free trial",
    };
    format!(
        r#"<form id="signup" class="mt-8 max-w-md" novalidate>
      <label for="email" class="mb-1.5 block text-[13px] font-medium">Your email</label>
      <div class="flex gap-2 max-sm:flex-col">
        <input id="email" name="email" type="email" autocomplete="email" required class="input h-10" placeholder="you@yourbusiness.com">
        <button class="btn btn-primary h-10 px-4" type="submit" data-cta>{button}</button>
      </div>
      <p class="hint mt-2">We email you a link to finish and choose a password. No card needed.</p>
      <p class="error mt-2" role="alert" data-error hidden></p>
    </form>
    <div id="sent" class="notice mt-8 max-w-md" role="status" tabindex="-1" hidden>
      <p class="font-medium">Check your inbox</p>
      <p class="mt-1 text-muted">If <span class="font-medium text-ink" data-sent-to></span> can sign up, a link is on its way. It works once, within an hour.</p>
    </div>
    <noscript><p class="hint mt-6">Sign-up needs JavaScript turned on in your browser.</p></noscript>"#
    )
}

fn facts_block(f: &Facts) -> String {
    let mut rows = vec![
        ("What it is", escape(&f.what())),
        (
            "Who it is for",
            "Small teams, agencies with several domains, and developers.".into(),
        ),
        ("Price", escape(&f.price())),
    ];
    let limits = f.limits();
    if !limits.is_empty() {
        rows.push(("Limits", escape(&limits)));
    }
    rows.push(("Access", escape(&f.access())));
    rows.push((
        "Attachments",
        "Up to 10 MB in a message you send from the browser or the API.".into(),
    ));
    rows.push((
        "Not included",
        "Calendars, contacts, a content spam filter and a virus scanner.".into(),
    ));
    rows.push((
        "Software",
        format!(r#"<a href="{SOURCE}">FayMail</a>, open source under the MIT licence."#),
    ));
    if let Some((name, url)) = f.owner {
        let name = escape(name);
        let by = match url {
            Some(url) => format!(r#"<a href="{}">{name}</a>"#, escape(url)),
            None => name,
        };
        rows.push(("Run by", by));
    }
    let mut out = String::from(r#"<dl class="facts mt-10">"#);
    for (term, text) in rows {
        write!(out, "<div><dt>{term}</dt><dd>{text}</dd></div>").unwrap();
    }
    out + "</dl>"
}

fn faq_block(questions: &[(String, String)]) -> String {
    let mut out = String::from(r#"<div class="mt-10 grid gap-x-12 gap-y-9 md:grid-cols-2">"#);
    for (q, a) in questions {
        write!(
            out,
            r#"<div class="question"><h3>{}</h3><p>{}</p></div>"#,
            escape(q),
            escape(a)
        )
        .unwrap();
    }
    out + "</div>"
}

fn mail_apps_block(f: &Facts) -> String {
    let Some(host) = f.imap["host"].as_str() else {
        return String::new();
    };
    let ports = [
        (&f.imap["smtp"]["tls_port"], "with TLS"),
        (&f.imap["smtp"]["starttls_port"], "with STARTTLS"),
    ];
    let smtp: Vec<String> = ports
        .iter()
        .filter_map(|(port, how)| Some(format!("{} {how}", port.as_i64()?)))
        .collect();
    let send = match smtp.is_empty() {
        true => String::new(),
        false => format!(" To send, use SMTP on port {}.", smtp.join(" or ")),
    };
    format!(
        "<h2>Which settings do mail apps need?</h2><p>To read mail, use IMAP on <code>{}</code>, port {}.{send} The user name is the full address. An admin switches mail apps on for each mailbox.</p>",
        escape(host),
        f.imap["port"]
    )
}

/// What the page says about itself, for machines. Only what is also visible.
fn json_ld(
    f: &Facts,
    page: &Page,
    title: &str,
    description: &str,
    questions: &[(String, String)],
) -> String {
    let (url, name) = (f.url, f.name);
    let mut organization = json!({"@type":"Organization","@id":format!("{url}/#organization"),
        "name":name,"url":format!("{url}/"),"logo":format!("{url}/apple-touch-icon.png")});
    if let Some((owner, site)) = f.owner {
        organization["parentOrganization"] = json!({"@type":"Organization","name":owner});
        if let Some(site) = site {
            organization["parentOrganization"]["url"] = json!(site);
        }
    }
    let mut graph = vec![
        organization,
        json!({"@type":"WebSite","@id":format!("{url}/#website"),"name":name,"url":format!("{url}/"),
            "inLanguage":"en","publisher":{"@id":format!("{url}/#organization")}}),
        json!({"@type":"WebPage","@id":format!("{url}{}",page.path),"url":format!("{url}{}",page.path),
            "name":title,"description":description,"inLanguage":"en","isPartOf":{"@id":format!("{url}/#website")}}),
    ];
    if page.path == "/" {
        // No offer: a price here would promise that anyone can buy.
        graph.push(json!({"@type":"SoftwareApplication","name":name,"url":format!("{url}/"),
            "applicationCategory":"BusinessApplication","operatingSystem":"Web","description":f.what(),
            "publisher":{"@id":format!("{url}/#organization")}}));
    }
    if !questions.is_empty() {
        let list: Vec<Value> = questions
            .iter()
            .map(|(q, a)| json!({"@type":"Question","name":q,"acceptedAnswer":{"@type":"Answer","text":a}}))
            .collect();
        graph.push(json!({"@type":"FAQPage","mainEntity":list}));
    }
    // A script element ends at the first "</", wherever it is.
    json!({"@context":"https://schema.org","@graph":graph})
        .to_string()
        .replace('<', "\\u003c")
}

fn render(f: &Facts, page: &Page, index: bool) -> String {
    let name = escape(f.name);
    let url = escape(f.url);
    let plain = |text: &str| text.replace("{{name}}", f.name);
    let (title, description) = (plain(page.title), plain(page.description));
    let questions = f.questions(page.path);
    let apps_feature = match f.apps() {
        true => {
            r#"<div class="feature"><h3>Use the apps you already have</h3><p>Read and send your mail on your phone, in Outlook or in Apple Mail.</p></div>"#
        }
        false => "",
    };
    let note = f.local.map_or(String::new(), |text| {
        format!(
            r#"<p class="mt-3 max-w-xl text-muted">{}</p>"#,
            escape(text)
        )
    });
    let first_step = match f.open {
        true => {
            "<h3>Sign up with your email</h3><p>We send you a link. Open it and choose a password. No card needed.</p>"
        }
        false => {
            "<h3>Get your invitation</h3><p>You receive a link by email. Open it and choose a password.</p>"
        }
    };
    let main = fill(
        page.body,
        &[
            ("name", &name),
            ("url", &url),
            ("access", &access_block(f)),
            ("access_answer", &escape(&f.access())),
            ("note", &note),
            ("first_step", first_step),
            ("or_apps", if f.apps() { " or their mail app" } else { "" }),
            ("apps_feature", apps_feature),
            ("price_answer", &escape(&f.price())),
            ("plans", &cards(f)),
            ("facts", &facts_block(f)),
            ("faq", &faq_block(&questions)),
            ("mail_apps", &mail_apps_block(f)),
        ],
    );
    let current = |path: &str| match path == page.path {
        true => r#" aria-current="page""#,
        false => "",
    };
    let links: String = f
        .links
        .iter()
        .map(|(label, url)| format!(r#"<a href="{}">{}</a>"#, escape(url), escape(label)))
        .collect();
    let runs_on = match f.name {
        "FayMail" => String::new(),
        _ => format!("{name} runs on "),
    };
    let robots = match index {
        true => "index, follow, max-image-preview:large",
        false => "noindex",
    };
    fill(
        include_str!("../../web/landing.html"),
        &[
            ("robots", robots),
            ("title", &escape(&title)),
            ("description", &escape(&description)),
            ("name", &name),
            ("canonical", &format!("{url}{}", page.path)),
            ("image", &format!("{url}{}", page.image)),
            ("image_alt", page.image_alt),
            (
                "json_ld",
                &json_ld(f, page, &title, &description, &questions),
            ),
            ("pricing_current", current("/pricing")),
            ("docs_current", current("/docs")),
            ("self_hosting_current", current("/self-hosting")),
            ("main", &main),
            ("runs_on", &runs_on),
            ("legal", &links),
        ],
    )
}

pub(super) async fn page(State(app): State<App>, uri: Uri) -> Response {
    let Some(page) = PAGES.iter().find(|p| p.path == uri.path()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match signup::public_info(&app).await {
        Ok(info) => crate::web::html(render(
            &Facts::new(&app, &info),
            page,
            app.site.public.index,
        )),
        Err(e) => {
            eprintln!("Public page failed: {e}");
            (StatusCode::SERVICE_UNAVAILABLE, "Try again in a moment.").into_response()
        }
    }
}

fn text(kind: &'static str, body: String) -> Response {
    ([(header::CONTENT_TYPE, kind)], body).into_response()
}

/// Everything is noindex by header unless listed, and a crawler must be able
/// to fetch a page to see that. Only the API and counting images are off limits.
pub(super) async fn robots(State(app): State<App>) -> Response {
    let mut body = String::from("User-agent: *\nDisallow: /v1/\nDisallow: /mcp\nDisallow: /o/\n");
    if let (true, Some(url)) = (app.site.public.index, &app.site.public_url) {
        write!(body, "\nSitemap: {url}/sitemap.xml\n").unwrap();
    }
    text("text/plain; charset=utf-8", body)
}

/// The public pages, and policies on the same site.
pub(super) async fn sitemap(State(app): State<App>) -> Response {
    let (true, Some(url)) = (app.site.public.index, &app.site.public_url) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(info) = signup::public_info(&app).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let facts = Facts::new(&app, &info);
    let own = facts
        .links
        .iter()
        .filter_map(|(_, link)| match link.strip_prefix(url.as_str()) {
            Some(path) if path.starts_with('/') => Some(link.clone()),
            None if link.starts_with('/') => Some(format!("{url}{link}")),
            _ => None,
        });
    let pages = PAGES.iter().map(|p| format!("{url}{}", p.path));
    let list: String = pages
        .chain(own)
        .map(|link| format!("  <url><loc>{}</loc></url>\n", escape(&link)))
        .collect();
    text(
        "application/xml; charset=utf-8",
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n{list}</urlset>\n"
        ),
    )
}

/// The same facts as the pages, in Markdown. See llmstxt.org.
pub(super) async fn llms(State(app): State<App>) -> Response {
    let (true, Some(url)) = (app.site.public.index, &app.site.public_url) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(info) = signup::public_info(&app).await else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let f = Facts::new(&app, &info);
    let mut out = format!("# {}\n\n> {}\n\n", f.name, f.what());
    writeln!(out, "- Price: {}", f.price()).unwrap();
    let limits = f.limits();
    if !limits.is_empty() {
        writeln!(out, "- Limits: {limits}").unwrap();
    }
    writeln!(out, "- Access: {}", f.access()).unwrap();
    out.push_str("\n## Pages\n\n");
    for p in &PAGES {
        let plain = |text: &str| text.replace("{{name}}", f.name);
        writeln!(
            out,
            "- [{}]({url}{}): {}",
            plain(p.title),
            p.path,
            plain(p.description)
        )
        .unwrap();
    }
    writeln!(
        out,
        "- [OpenAPI file]({url}/openapi.yaml): every API route, field and error"
    )
    .unwrap();
    out.push_str("\n## Questions\n");
    for (q, a) in f.questions("/").iter().chain(&f.questions("/pricing")[..5]) {
        write!(out, "\n### {q}\n\n{a}\n").unwrap();
    }
    text("text/plain; charset=utf-8", out)
}

/// Web pages rather than API routes, so they are not in openapi.yaml.
pub(super) fn router(saas: bool) -> Router<App> {
    let mut list = vec![("/robots.txt", get(robots))];
    if saas {
        list.extend(["/", "/pricing", "/docs", "/self-hosting"].map(|p| (p, get(page))));
        list.push(("/sitemap.xml", get(sitemap)));
        list.push(("/llms.txt", get(llms)));
    }
    list.into_iter()
        .fold(Router::new(), |r, (path, page)| r.route(path, page))
}

/// Keeps everything but the listed pages out of search results: the
/// dashboard, password and invitation links, unsubscribe pages and the API.
pub(super) async fn noindex(State(app): State<App>, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let listed = PAGES.iter().any(|p| p.path == path) || ASSETS.contains(&path);
    let public = app.site.public.index && listed;
    let mut response = next.run(request).await;
    if !public || !response.status().is_success() {
        response
            .headers_mut()
            .insert("x-robots-tag", HeaderValue::from_static("noindex"));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_and_descriptions_fit_a_search_result() {
        let mut seen = std::collections::BTreeSet::new();
        for p in &PAGES {
            let title = p.title.replace("{{name}}", "FayMail");
            let description = p.description.replace("{{name}}", "FayMail");
            assert!((30..=60).contains(&title.chars().count()), "{title}");
            assert!(
                (100..=160).contains(&description.chars().count()),
                "{} {description}",
                description.len()
            );
            assert!(seen.insert(title) && seen.insert(description));
            assert_eq!(p.body.matches("<h1").count(), 1, "{}", p.path);
        }
    }

    #[test]
    fn inserted_text_is_not_a_template() {
        assert_eq!(
            fill("a {{x}} b", &[("x", "{{y}}"), ("y", "no")]),
            "a {{y}} b"
        );
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(storage(314572800), "300 MB");
    }
}
