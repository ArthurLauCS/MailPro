//! 把一封原始邮件（.eml / IMAP 取回的 RFC 822 字节）变成查看器要显示的内容。

use crate::sanitize::{self, Clean};
use lettre::message::Mailbox;
use mail_parser::{MessagePart, MessageParser, PartKind};
use regex::{Captures, Regex};
use std::path::Path;
use std::sync::LazyLock;

/// 纯文本里的网址。`text_to_html` 已把 `<>&` 转义，网址里的 `&` 成了 `&amp;`，遇到 `&lt;` `&gt;` 即止
static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https?://(?:[^\s<>"&]|&amp;)+"#).unwrap());

pub struct Message {
    pub subject: String,
    pub from: String,
    /// 收件人，`名字 <地址>` 用逗号分隔
    pub to: String,
    /// 清洗后的正文；纯文本邮件由 mail-parser 转成 HTML、网址补成链接后同样清洗
    pub body: Clean,
    /// 按 `body.cids` 下标对应的内嵌资源：(Content-Type, 内容)
    pub inline: Vec<Option<(String, Vec<u8>)>>,
    pub attachments: Vec<Attachment>,
}

/// 收到的附件，或写信时加的文件
#[derive(Clone, PartialEq, Debug)]
pub struct Attachment {
    /// 已换掉 Windows 文件名里不许有的字符
    pub name: String,
    pub ctype: String,
    /// 解码后的内容
    pub data: Vec<u8>,
}

impl Attachment {
    /// 读一个本地文件，类型按扩展名推断
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let name = file_name(&path.file_name().unwrap_or_default().to_string_lossy());
        let ctype = mime_guess::from_path(path).first_or_octet_stream().to_string();
        Ok(Attachment { name, ctype, data: std::fs::read(path)? })
    }
}

pub fn parse(raw: &[u8]) -> Option<Message> {
    let msg = MessageParser::new().parse(raw)?;
    let show = |m: mail_parser::Mailbox| match (m.name(), m.address()) {
        (Some(n), Some(a)) => format!("{n} <{a}>"),
        (n, a) => n.or(a).unwrap_or_default().to_string(),
    };
    let from = msg.from().and_then(|l| l.first()).map(show);
    let to: Vec<String> = msg.to().map(|l| l.mailboxes().map(show).collect()).unwrap_or_default();
    let mut html = msg.body_html(0).unwrap_or_default().into_owned();
    if msg.html_body().next().is_some_and(|p| matches!(p.kind(), PartKind::Text)) {
        html = linkify(&html);
    }
    let body = sanitize::clean(&html);
    let inline = body
        .cids
        .iter()
        .map(|cid| {
            let part = msg.parts().find(|p| p.content_id().map(|id| id.trim_matches(['<', '>'])) == Some(cid))?;
            Some((content_type(&part), part.decoded().into_owned()))
        })
        .collect();
    // 正文以外的部分都算附件，正文里按 cid: 显示了的图片除外
    let attachments = msg
        .attachments()
        .filter(|p| !p.content_id().is_some_and(|id| body.cids.iter().any(|c| c == id.trim_matches(['<', '>']))))
        .map(|p| {
            let ctype = content_type(&p);
            let name = p.attachment_name().map(file_name).filter(|n| !n.is_empty()).unwrap_or_else(|| {
                let ext = mime_guess::get_mime_extensions_str(ctype.split(';').next().unwrap_or_default()).and_then(|e| e.first());
                ext.map_or("attachment".into(), |e| format!("attachment.{e}"))
            });
            Attachment { name, ctype, data: p.decoded().into_owned() }
        })
        .collect();
    Some(Message {
        subject: msg.subject().unwrap_or_default().to_string(),
        from: from.unwrap_or_default(),
        to: to.join(", "),
        body,
        inline,
        attachments,
    })
}

/// `类型/子类型`，有 charset 时带上；没写的当 application/octet-stream
fn content_type(p: &MessagePart) -> String {
    let Some(c) = p.content_type() else { return "application/octet-stream".into() };
    let ct = format!("{}/{}", c.ctype(), c.subtype().unwrap_or("octet-stream"));
    match c.attribute("charset") {
        Some(cs) => format!("{ct}; charset={cs}"),
        None => ct,
    }
}

/// 列表里显示的正文开头：纯文本正文（只有 HTML 时转成文本）的前 100 个字（列表一行放得下），空白合成一个空格
pub fn snippet(raw: &[u8]) -> String {
    let text = MessageParser::new().parse(raw).and_then(|m| m.body_text(0).map(|t| t.into_owned())).unwrap_or_default();
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(100).collect()
}

/// 换掉 Windows 文件名里不许有的字符，去掉首尾空白
fn file_name(s: &str) -> String {
    s.chars().map(|c| if c.is_control() || r#"\/:*?"<>|"#.contains(c) { '_' } else { c }).collect::<String>().trim().to_string()
}

/// 回复、转发、接着写草稿要用的原信内容
pub struct Original {
    /// 都带尖括号
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    /// Date 头，Unix 秒
    pub date: Option<i64>,
    pub subject: String,
    pub from: Vec<Mailbox>,
    pub reply_to: Vec<Mailbox>,
    pub to: Vec<Mailbox>,
    pub cc: Vec<Mailbox>,
    pub bcc: Vec<Mailbox>,
    /// 纯文本正文，换行为 `\n`；只有 HTML 时由 mail-parser 转成文本
    pub text: String,
}

pub fn original(raw: &[u8]) -> Option<Original> {
    let msg = MessageParser::new().parse(raw)?;
    let boxes = |l: Option<mail_parser::AddressList>| -> Vec<Mailbox> {
        l.map(|l| l.mailboxes().filter_map(|m| Some(Mailbox::new(m.name().map(Into::into), m.address()?.parse().ok()?))).collect()).unwrap_or_default()
    };
    let ids = |l: Option<mail_parser::TextList>| -> Vec<String> { l.map(|l| l.iter().map(|id| format!("<{id}>")).collect()).unwrap_or_default() };
    Some(Original {
        message_id: msg.message_id().map(|id| format!("<{id}>")),
        in_reply_to: ids(msg.in_reply_to()).pop(),
        references: ids(msg.references()),
        date: msg.date().map(|d| d.to_timestamp()),
        subject: msg.subject().unwrap_or_default().to_string(),
        from: boxes(msg.from()),
        reply_to: boxes(msg.reply_to()),
        to: boxes(msg.to()),
        cc: boxes(msg.cc()),
        bcc: boxes(msg.bcc()),
        text: msg.body_text(0).unwrap_or_default().replace("\r\n", "\n").trim_end().to_string(),
    })
}

impl Original {
    /// 回复的收件人和抄送：回给 Reply-To，没有就回发件人；全部回复再加上原收件人、抄送。
    /// 都去掉自己（`me`）和重复的；回的是自己发的信时改回给原收件人
    pub fn recipients(&self, all: bool, me: &str) -> (Vec<Mailbox>, Vec<Mailbox>) {
        let mut seen = vec![me.to_ascii_lowercase()];
        let mut keep = |list: &[Mailbox]| {
            let mut out = Vec::new();
            for m in list {
                let addr = m.email.to_string().to_ascii_lowercase();
                if !seen.contains(&addr) {
                    seen.push(addr);
                    out.push(m.clone());
                }
            }
            out
        };
        let mut to = keep(if self.reply_to.is_empty() { &self.from } else { &self.reply_to });
        if all || to.is_empty() {
            to.extend(keep(&self.to));
        }
        let cc = if all { keep(&self.cc) } else { Vec::new() };
        (to, cc)
    }

    /// 回复时的 In-Reply-To 和 References
    pub fn thread(&self) -> (Option<String>, Vec<String>) {
        let mut refs = self.references.clone();
        refs.extend(self.message_id.clone().filter(|id| !refs.contains(id)));
        (self.message_id.clone(), refs)
    }
}

/// 回复的主题：前加 `Re: `，已经有了就不加（不分大小写）
pub fn reply_subject(s: &str) -> String {
    prefixed(s, "Re: ", &["re:"])
}

/// 转发的主题：前加 `Fwd: `，已有 `Fwd:` / `Fw:` 就不加
pub fn forward_subject(s: &str) -> String {
    prefixed(s, "Fwd: ", &["fwd:", "fw:"])
}

fn prefixed(s: &str, prefix: &str, known: &[&str]) -> String {
    let lower = s.to_lowercase();
    if known.iter().any(|k| lower.starts_with(k)) { s.to_string() } else { format!("{prefix}{s}") }
}

/// 引用原文：每行前加 `> `，空行只加 `>`
pub fn quote(text: &str) -> String {
    text.lines().map(|l| if l.is_empty() { ">".to_string() } else { format!("> {l}") }).collect::<Vec<_>>().join("\n")
}

/// 把纯文本转成的 HTML 里的网址包成 `<a>`；句末标点不算网址
fn linkify(html: &str) -> String {
    URL.replace_all(html, |c: &Captures| {
        let url = c[0].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', '\'']);
        format!(r#"<a href="{url}">{url}</a>{}"#, &c[0][url.len()..])
    })
    .into_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn links_plain_text() {
        let m = super::parse(b"Subject: x\r\nContent-Type: text/plain\r\n\r\nSee https://a.example/t?code=1&b=2. Or <https://b.example/>\r\n").unwrap();
        assert_eq!(m.body.links, ["https://a.example/t?code=1&b=2", "https://b.example/"]);
        assert!(m.body.html.contains(r#"">https://b.example/</a>&gt;"#), "{}", m.body.html);
    }

    #[test]
    fn snippet_and_recipients() {
        let raw = b"From: a@x\r\nTo: Li <li@x>, w@x\r\nContent-Type: text/html\r\n\r\n<p>Hi&nbsp;all,</p>\r\n<p>  see   you</p>\r\n";
        assert_eq!(super::snippet(raw), "Hi all, see you");
        assert_eq!(super::parse(raw).unwrap().to, "Li <li@x>, w@x");
        assert_eq!(super::snippet(format!("Subject: x\r\n\r\n{}", "字".repeat(300)).as_bytes()).chars().count(), 100);
    }

    #[test]
    fn lists_attachments() {
        let raw = "From: a@x\r\nSubject: s\r\nContent-Type: multipart/mixed; boundary=m\r\n\r\n\
            --m\r\nContent-Type: multipart/related; boundary=r\r\n\r\n\
            --r\r\nContent-Type: text/html\r\n\r\n<img src=\"cid:logo\">\r\n\
            --r\r\nContent-Type: image/png\r\nContent-ID: <logo>\r\n\r\nPNG\r\n--r--\r\n\
            --m\r\nContent-Type: text/plain; charset=gbk\r\nContent-Disposition: attachment; filename*=utf-8''%E6%8A%A5/%E5%91%8A.txt\r\n\
            Content-Transfer-Encoding: base64\r\n\r\nsuLK1A==\r\n\
            --m\r\nContent-Type: message/rfc822\r\n\r\nSubject: inner\r\n\r\nhi\r\n--m--\r\n";
        let m = super::parse(raw.as_bytes()).unwrap();
        // 正文里显示了的 cid 图片不算；文件名里的 / 换掉；GBK 文本按原字节保存
        let a = &m.attachments;
        assert_eq!(a.len(), 2, "{a:?}");
        assert_eq!((a[0].name.as_str(), a[0].ctype.as_str(), a[0].data.as_slice()), ("报_告.txt", "text/plain; charset=gbk", &[0xB2, 0xE2, 0xCA, 0xD4][..]));
        assert_eq!((a[1].name.as_str(), a[1].ctype.as_str()), ("attachment.eml", "message/rfc822"));
        assert!(a[1].data.starts_with(b"Subject: inner"));
    }

    #[test]
    fn prepares_replies() {
        let raw = b"From: Li <li@x.com>\r\nTo: me@x.com, Wang <w@x.com>\r\nCc: ME@x.com, z@x.com, w@x.com\r\nSubject: RE: plan\r\n\
            Message-ID: <b@x.com>\r\nReferences: <a@x.com>\r\nDate: Mon, 26 Oct 2026 08:00:00 +0000\r\n\r\nline 1\r\n\r\nline 2\r\n\r\n";
        let o = super::original(raw).unwrap();
        let emails = |l: &[super::Mailbox]| l.iter().map(|m| m.email.to_string()).collect::<Vec<_>>();
        let (to, cc) = o.recipients(false, "me@x.com");
        assert_eq!((emails(&to), emails(&cc)), (vec!["li@x.com".to_string()], vec![]));
        // 全部回复：去掉自己（不分大小写）和已在收件人里的
        let (to, cc) = o.recipients(true, "me@x.com");
        assert_eq!((emails(&to), emails(&cc)), (vec!["li@x.com".to_string(), "w@x.com".into()], vec!["z@x.com".to_string()]));
        // 回自己发的信：改回给原收件人
        assert_eq!(emails(&o.recipients(false, "li@x.com").0), ["me@x.com", "w@x.com"]);
        assert_eq!(o.thread(), (Some("<b@x.com>".into()), vec!["<a@x.com>".into(), "<b@x.com>".into()]));
        assert_eq!(o.date, Some(1_793_001_600));
        assert_eq!(super::quote(&o.text), "> line 1\n>\n> line 2");
        assert_eq!((super::reply_subject(&o.subject), super::reply_subject("plan")), ("RE: plan".into(), "Re: plan".into()));
        assert_eq!((super::forward_subject("FW: plan"), super::forward_subject("plan")), ("FW: plan".into(), "Fwd: plan".into()));
    }
}
