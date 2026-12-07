//! 主窗口：顶栏（写邮件、刷新、搜索、待看新信、深浅色、浏览器、语言）和新信横幅，下面是账号轨道 / 文件夹栏 / 邮件列表 / 阅读区，
//! 列表和阅读区的栏宽可拖。同步在后台引擎（[`engine`]）里跑，这里读数据库、发命令、按引擎的事件刷新。

mod cards;
mod compose;

use crate::i18n::{EN, Lang, ROLES, T, ZH, t};
use crate::theme::{self, BODY, DISPLAY, MONO, R_LG, R_MD};
use crate::{browser, tray, webview};
use cards::{Card, Cards, Op};
use compose::{Compose, Respond};
use chrono::{DateTime, Datelike, Local};
use futures::StreamExt;
use futures::channel::mpsc::UnboundedSender;
use futures::channel::oneshot;
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Bounds, ClickEvent, ClipboardItem, Context, DismissEvent, Div, DragMoveEvent, ElementId, Entity, FontWeight, Hsla, KeyBinding, Modifiers, MouseButton,
    PathPromptOptions, Pixels, ScrollStrategy, SharedString, Subscription, Task, UniformListScrollHandle, WeakEntity, Window, actions, canvas, div, hsla, px,
    relative, uniform_list, white,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::dialog::Dialog;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{ContextMenuExt, DropdownMenu, PopupMenuItem};
use gpui_component::notification::Notification;
use gpui_component::scroll::ScrollableElement;
use gpui_component::theme::Theme;
use gpui_component::tooltip::Tooltip;
use gpui_component::{ActiveTheme, Disableable, Icon, Sizable, WindowExt, h_flex, v_flex};
use gpui_kit_assets::IconName;
use mailpro_core::cred;
use mailpro_core::engine::{self, BodyError, Cmd, Event};
use mailpro_core::imap::{self, folder_name};
use mailpro_core::link::{self, Link};
use mailpro_core::message::{Attachment, Message};
use mailpro_core::smtp::{self, Mail};
use mailpro_core::store::{self, Account, Folder, Header, Store};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;
use webview2_com::Microsoft::Web::WebView2::Win32::{COREWEBVIEW2_COLOR, ICoreWebView2Controller};
use windows::Win32::Foundation::{HWND, RECT};

/// 邮件列表一行的高度；虚拟列表要求每行等高
const ROW: f32 = 82.;
/// 列表栏最窄（也是默认）、最宽的宽度；最窄时英文顶栏的筛选、五位数的封数和未读数、全部标已读按钮仍放得下
const LIST_MIN: f32 = 440.;
const LIST_MAX: f32 = 800.;

// F5：刷新全部邮箱
actions!(mailpro, [Refresh]);

struct Acct {
    acc: Account,
    /// 文件夹及未读数，按 [`Store::folders`] 的顺序
    folders: Vec<(Folder, u32)>,
    /// 收件箱的待看新信，新的在前
    fresh: Vec<Header>,
    /// 连接断开的原因，重新连上后清掉
    error: Option<String>,
    /// Outlook 授权失效，停止同步，要重新登录；error 同时置上
    expired: bool,
}

impl Acct {
    /// 收件箱及其未读数
    fn inbox(&self) -> Option<&(Folder, u32)> {
        self.folders.iter().find(|f| f.0.role.as_deref() == Some("inbox"))
    }
}

/// 列表显示什么：三个聚合视图，或一个账号的一个文件夹（文件夹还没列出来时为 0）
#[derive(Clone, Copy, PartialEq)]
enum View {
    Inboxes,
    Fresh,
    Starred,
    Folder(i64, i64),
}

/// 列表栏和阅读区之间的分隔条拖动中；不画东西跟着鼠标
struct Splitter;

impl Render for Splitter {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

/// 分隔条：中间一条细线，悬停时线上浮出一小段粗条
fn splitter(theme: &Theme) -> impl IntoElement {
    div()
        .id("splitter")
        .group("splitter")
        .flex_none()
        .w(px(5.))
        .h_full()
        .flex()
        .justify_center()
        .items_center()
        .bg(theme.background)
        .cursor_col_resize()
        .child(div().w(px(1.)).h_full().bg(theme.border))
        .child(div().absolute().w(px(3.)).h(px(32.)).rounded_full().group_hover("splitter", |d| d.bg(theme.muted_foreground)))
        .on_drag(Splitter, |_, _, _, cx| cx.new(|_| Splitter))
}

/// 拖动中的账号，跟着鼠标画一个强调色的小条
#[derive(Clone)]
struct DraggedAccount {
    id: i64,
    email: SharedString,
}

impl Render for DraggedAccount {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div().px_3().py_1().rounded(R_MD).bg(theme.primary).text_color(theme.primary_foreground).text_sm().font_weight(FontWeight::SEMIBOLD).child(self.email.clone())
    }
}

/// 对邮件的操作，阅读区操作栏、右键菜单和列表行的悬停图标共用；bool 为设上还是去掉
#[derive(Clone, Copy)]
enum Act {
    Archive,
    Delete,
    Move,
    Seen(bool),
    Star(bool),
}

enum Body {
    Loading,
    /// 正文在 [`webview::Current`] 里
    Shown,
    Failed(String),
}

struct Reading {
    /// 0 为命令行打开的 .eml，不属于任何账号，不加载远程图片
    account: i64,
    folder: i64,
    uid: u32,
    /// 0 为不知道（命令行打开的 .eml）
    date: i64,
    subject: String,
    from: String,
    /// 发件人地址，按它查“总是加载图片”名单
    addr: String,
    /// 收件人，正文到了才有
    to: String,
    body: Body,
    /// 每张远程图片的域名，正文到了才有
    hosts: Vec<String>,
    /// 查看器在本地挡下的请求的域名
    blocked: Vec<String>,
    /// 这次查看加载远程图片（按封允许只管这一次）
    images: bool,
    /// 发件人在“总是加载图片”名单里
    trusted: bool,
}

impl Reading {
    fn new(account: i64, folder: i64, uid: u32, date: i64, subject: String, from: String, addr: String, trusted: bool) -> Self {
        let (to, body, hosts, blocked) = (String::new(), Body::Loading, Vec::new(), Vec::new());
        Reading { account, folder, uid, date, subject, from, addr, to, body, hosts, blocked, images: trusted, trusted }
    }

    fn shown(&mut self, m: &Message) {
        (self.subject, self.from, self.to, self.body) = (m.subject.clone(), m.from.clone(), m.to.clone(), Body::Shown);
        self.hosts = m.body.images.iter().filter_map(|u| link::host(u)).collect();
    }
}

/// 点链接后的确认对话框
struct LinkDlg {
    raw: String,
    link: Link,
    /// 正在等 AdsPower 打开环境
    busy: bool,
    error: Option<String>,
}

/// AdsPower 环境设置对话框
struct AdsDlg {
    id: Entity<InputState>,
    key: Entity<InputState>,
    /// 凭据管理器里已有 key
    saved: bool,
    error: Option<String>,
}

/// 添加账号 / 账号设置对话框的内容
struct Form {
    /// 账号设置时为该账号，改代理、发信名字和发信服务器
    account: Option<Account>,
    email: Entity<InputState>,
    secret: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    smtp_host: Entity<InputState>,
    smtp_port: Entity<InputState>,
    name: Entity<InputState>,
    proxy: Entity<InputState>,
    busy: bool,
    error: Option<String>,
}

pub struct MailPro {
    db: Store,
    path: String,
    cmd: UnboundedSender<Cmd>,
    accounts: Vec<Acct>,
    view: View,
    /// 列表顶部的筛选：0 为全部，否则 [`store::UNREAD`]、[`store::STARRED`]、[`store::ATTACHED`] 之一
    filter: u8,
    /// 列表里的邮件头，新的在前
    headers: Vec<Header>,
    /// 当前视图（连同搜索词，不看筛选）的未读数，显示在“未读”筛选上
    unread: u32,
    /// 列表里的邮件来自多个文件夹（聚合视图、按全部邮箱搜），每行标出账号
    mixed: bool,
    /// 列表里选中的邮件（uid），都在 `picked_in` 这个（账号，文件夹）里：列表来自多个文件夹时只能在同一个里多选。
    /// 只选一封且打开了时阅读区显示它，否则显示选了几封
    picked: HashSet<u32>,
    picked_in: (i64, i64),
    /// Shift 点选的起点：上次直接点或 Ctrl 点的那封
    anchor: Option<u32>,
    /// 搜索框；有字时列表显示搜索结果
    query: Entity<InputState>,
    /// 搜索范围：全部账号的全部文件夹，否则只搜当前视图
    search_all: bool,
    /// 打字停顿后再搜的计时
    search: Task<()>,
    /// 右键菜单开着时有值。这时正文藏起来：盖在正文上的菜单项点不到，点击会落进 WebView2
    menu: Option<Subscription>,
    scroll: UniformListScrollHandle,
    load: Task<()>,
    reading: Option<Reading>,
    current: webview::Current,
    web: Option<ICoreWebView2Controller>,
    /// 收当前查看器事件的任务；换掉就不再收旧查看器的
    web_events: Task<()>,
    /// 上次给 WebView2 的位置（物理像素）和可见性，没变就不再设
    placed: Rc<Cell<Option<(RECT, bool)>>>,
    /// 阅读区操作栏各按钮带文字时量到的宽度，和这一帧是否放不下文字、只显示图标（见 [`Self::toolbar`]）
    bar: Rc<RefCell<(HashMap<&'static str, Pixels>, bool)>>,
    /// 每次显示新邮件加一，让 WebView2 重新加载
    seq: u32,
    form: Option<Entity<Form>>,
    compose: Option<Entity<Compose>>,
    /// 点开的草稿（文件夹 id，uid），正文到了就接着写
    edit: Option<(i64, u32)>,
    /// 打开链接用的浏览器，格式见 [`browser`]
    browser: String,
    /// 文件夹栏开着；收起存在设置 `panel` 里（0），重启后保持
    show_folders: bool,
    /// 深浅色，None 为跟随系统；存在设置 `theme` 里（light / dark）
    mode: Option<bool>,
    /// 在这个账号的单账号视图里点了横幅的“稍后”：那里的横幅收起，别的账号再来新信才又显示
    snoozed: Option<i64>,
    tray: tray::Tray,
    /// 右下角的新信卡片
    cards: Entity<Cards>,
    /// 收件箱 id → 已经弹过卡片的最大 uid，见 [`MailPro::notify_new`]
    notified: HashMap<i64, u32>,
    /// 读好列表后要打开的那封（文件夹 id，uid）
    goto: Option<(i64, u32)>,
    /// 手动刷新还没同步完的账号 id；非空时刷新按钮转圈
    refreshing: HashSet<i64>,
    /// 鼠标下的列表行，它右上角浮出快捷操作
    hovered: Option<usize>,
    /// 列表栏宽度，拖分隔条改
    list_w: Pixels,
}

impl MailPro {
    /// `eml`：命令行带了 .eml 时直接显示这封，隐私测试用
    pub fn new(db: Store, path: String, eml: Option<Message>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mode = match db.setting("theme").ok().flatten().as_deref() {
            Some("dark") => Some(true),
            Some("light") => Some(false),
            _ => None,
        };
        theme::apply(mode.unwrap_or_else(|| theme::system_dark(window)), window, cx);
        // 跟随系统时系统换了深浅色就跟着换
        cx.observe_window_appearance(window, |v, window, cx| {
            if v.mode.is_none() {
                v.set_dark(theme::system_dark(window), window, cx);
            }
        })
        .detach();

        let (cmd, mut events) = engine::spawn(path.clone());
        cx.spawn_in(window, async move |this, cx| {
            while let Some(e) = events.next().await {
                if this.update_in(cx, |v, window, cx| v.on_engine(e, window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        // 关窗口时藏到托盘存在设置 `tray` 里（1），默认缩到任务栏
        let to_tray = db.setting("tray").ok().flatten().as_deref() == Some("1");
        let tray = tray::Tray::new(&path, hwnd(window), t(cx), to_tray, tx);
        cx.spawn_in(window, async move |this, cx| {
            while let Some(e) = rx.next().await {
                if this.update_in(cx, |v, window, cx| v.on_tray(e, window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let cards = cx.new(|_| Cards::new(tx));
        cx.spawn_in(window, async move |this, cx| {
            while let Some(op) = rx.next().await {
                if this.update_in(cx, |v, window, cx| v.on_card(op, window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        // 主窗口到了前台，卡片收起，由横幅接手
        cx.observe_window_activation(window, |v, window, cx| {
            if window.is_window_active() {
                v.cards.update(cx, |c, cx| c.retain(|_| false, cx));
            }
        })
        .detach();
        // 焦点在哪都算：没有元素处理的动作最后交给全局处理
        cx.bind_keys([KeyBinding::new("f5", Refresh, None)]);
        let view = cx.entity().downgrade();
        App::on_action(cx, move |_: &Refresh, cx| drop(view.update(cx, |v, cx| v.refresh(cx))));
        // 关窗口只是缩到任务栏或藏到托盘，继续收信；从托盘菜单退出
        window.on_window_should_close(cx, |window, _| {
            tray::close(hwnd(window));
            false
        });

        let current = webview::Current::default();
        let reading = eml.map(|m| {
            let mut r = Reading::new(0, 0, 0, 0, String::new(), String::new(), String::new(), false);
            r.shown(&m);
            *current.borrow_mut() = Some(m);
            r
        });
        let query = cx.new(|cx| InputState::new(window, cx).placeholder(t(cx).search).clean_on_escape());
        cx.subscribe_in(&query, window, |v, _, e: &InputEvent, _, cx| {
            if matches!(e, InputEvent::Change) {
                v.search_later(cx);
            }
        })
        .detach();
        let browser = db.setting("browser").ok().flatten().unwrap_or_default();
        let show_folders = db.setting("panel").ok().flatten().as_deref() != Some("0");
        let mut v = MailPro {
            db,
            path,
            cmd,
            accounts: Vec::new(),
            view: View::Inboxes,
            filter: 0,
            headers: Vec::new(),
            unread: 0,
            mixed: false,
            picked: HashSet::new(),
            picked_in: (0, 0),
            anchor: None,
            query,
            search_all: false,
            search: Task::ready(()),
            menu: None,
            scroll: UniformListScrollHandle::new(),
            load: Task::ready(()),
            reading,
            current,
            web: None,
            web_events: Task::ready(()),
            placed: Rc::default(),
            bar: Rc::default(),
            seq: 0,
            form: None,
            compose: None,
            edit: None,
            browser,
            show_folders,
            mode,
            snoozed: None,
            tray,
            cards,
            notified: HashMap::new(),
            goto: None,
            refreshing: HashSet::new(),
            hovered: None,
            list_w: px(LIST_MIN),
        };
        v.viewer(window, cx);
        v.reload_accounts(cx);
        v.load(false, cx);
        v
    }

    /// 建正文查看器，深浅色跟当前主题；已有的先关掉
    fn viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(c) = self.web.take() {
            let _ = unsafe { c.Close() };
        }
        self.placed.set(None);
        let bg = cx.theme().is_dark().then(|| {
            let c = cx.theme().background.to_rgb();
            let u = |v: f32| (v * 255.).round() as u8;
            COREWEBVIEW2_COLOR { A: 255, R: u(c.r), G: u(c.g), B: u(c.b) }
        });
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        webview::create(hwnd(window), self.current.clone(), tx, bg).expect("WebView2");
        self.web_events = cx.spawn_in(window, async move |this, cx| {
            while let Some(e) = rx.next().await {
                if this.update_in(cx, |v, window, cx| v.on_webview(e, window, cx)).is_err() {
                    break;
                }
            }
        });
    }

    /// 换深浅色；正文的深色只能在建查看器时给，换了就重建
    fn set_dark(&mut self, dark: bool, window: &mut Window, cx: &mut Context<Self>) {
        if dark != cx.theme().is_dark() {
            theme::apply(dark, window, cx);
            self.viewer(window, cx);
        }
    }

    /// 顶栏的深浅色菜单：跟随系统（None）、浅色、深色
    fn set_mode(&mut self, mode: Option<bool>, window: &mut Window, cx: &mut Context<Self>) {
        let _ = self.db.set_setting("theme", mode.map_or("", |dark| if dark { "dark" } else { "light" }));
        self.mode = mode;
        self.set_dark(mode.unwrap_or_else(|| theme::system_dark(window)), window, cx);
        cx.notify();
    }

    fn reload_accounts(&mut self, cx: &mut App) {
        let old = std::mem::take(&mut self.accounts);
        // 拖动排过的顺序存在设置 `order` 里（空格分隔的 id），没排过的按添加顺序接在后面
        let order: Vec<i64> = self.db.setting("order").ok().flatten().unwrap_or_default().split_whitespace().filter_map(|s| s.parse().ok()).collect();
        let mut accounts = self.db.accounts().unwrap_or_default();
        accounts.sort_by_key(|a| order.iter().position(|&id| id == a.id).unwrap_or(usize::MAX));
        for acc in accounts {
            let (error, expired) = old.iter().find(|a| a.acc.id == acc.id).map_or((None, false), |a| (a.error.clone(), a.expired));
            let id = acc.id;
            self.accounts.push(Acct { acc, folders: Vec::new(), fresh: Vec::new(), error, expired });
            self.reload_folders(id, cx);
        }
    }

    /// 重读账号的文件夹、未读数和待看新信；托盘、任务栏和窗口标题跟着改（窗口藏着时不画，只能在这里改），
    /// 不再是待看新信的卡片收起
    fn reload_folders(&mut self, account: i64, cx: &mut App) {
        let db = &self.db;
        let Some(a) = self.accounts.iter_mut().find(|a| a.acc.id == account) else { return };
        a.folders = db.folders(account).unwrap_or_default().into_iter().map(|f| (db.stats(f.id).map_or(0, |s| s.1), f)).map(|(n, f)| (f, n)).collect();
        let inbox = a.inbox().map(|f| f.0.id);
        a.fresh = inbox.map(|id| db.list(&[id], store::FRESH, &[]).unwrap_or_default()).unwrap_or_default();
        // 第一次读到收件箱时（启动时，或新加的账号列出文件夹时）记下最大的 uid，此后新到的待看新信才弹通知
        if let Some(id) = inbox {
            self.notified.entry(id).or_insert_with(|| db.max_uid(id).unwrap_or(0));
        }
        let fresh: HashSet<u32> = a.fresh.iter().map(|h| h.uid).collect();
        self.cards.update(cx, |c, cx| c.retain(|card| card.account != account || fresh.contains(&card.h.uid), cx));
        self.tray.counts(self.fresh_total(), self.unread_total());
    }

    /// 全部账号的待看新信数
    fn fresh_total(&self) -> usize {
        self.accounts.iter().map(|a| a.fresh.len()).sum()
    }

    /// 全部收件箱的未读数
    fn unread_total(&self) -> u32 {
        self.accounts.iter().filter_map(Acct::inbox).map(|f| f.1).sum()
    }

    /// 把账号 `from` 挪到 `to` 的位置：往下拖落在它后面，往上拖落在它前面
    fn move_account(&mut self, from: i64, to: i64, cx: &mut Context<Self>) {
        let pos = |id| self.accounts.iter().position(|a| a.acc.id == id);
        let (Some(i), Some(j)) = (pos(from), pos(to)) else { return };
        let a = self.accounts.remove(i);
        self.accounts.insert(j, a);
        let ids: Vec<_> = self.accounts.iter().map(|a| a.acc.id.to_string()).collect();
        let _ = self.db.set_setting("order", &ids.join(" "));
        cx.notify();
    }

    /// 全部账号立即全量同步；上一次还没完时不重复发
    fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.refreshing.is_empty() {
            self.refreshing = self.accounts.iter().map(|a| a.acc.id).collect();
            let _ = self.cmd.unbounded_send(Cmd::Refresh);
            cx.notify();
        }
    }

    /// 账号的单账号视图：收件箱，没有就第一个文件夹，还没列出文件夹时为 0
    fn inbox_view(&self, account: i64) -> View {
        let a = self.accounts.iter().find(|a| a.acc.id == account);
        View::Folder(account, a.and_then(|a| a.inbox().or(a.folders.first())).map_or(0, |f| f.0.id))
    }

    /// 正在看的账号：单账号视图时有
    fn view_account(&self) -> Option<i64> {
        match self.view {
            View::Folder(account, _) => Some(account),
            _ => None,
        }
    }

    /// 换列表显示的内容；同一个就只重新读
    fn select(&mut self, view: View, cx: &mut Context<Self>) {
        if self.view != view {
            self.view = view;
            self.headers.clear();
            (self.picked, self.anchor) = (HashSet::new(), None);
            self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        }
        self.load(false, cx);
    }

    /// 点轨道、文件夹栏切视图：不再搜索
    fn go(&mut self, view: View, window: &mut Window, cx: &mut Context<Self>) {
        self.query.update(cx, |q, cx| q.clean(window, cx));
        self.select(view, cx);
    }

    /// 切到账号的这个文件夹，`uid` 给定时读好列表后打开它；清掉搜索和筛选，免得它不在列表里
    fn reveal(&mut self, account: i64, folder: i64, uid: Option<u32>, window: &mut Window, cx: &mut Context<Self>) {
        self.filter = 0;
        self.goto = uid.map(|uid| (folder, uid));
        self.go(View::Folder(account, folder), window, cx);
    }

    fn set_filter(&mut self, filter: u8, cx: &mut Context<Self>) {
        self.filter = filter;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.load(false, cx);
    }

    /// 已知晓：`mail`（文件夹 id，uid）给定时只去掉这封的待看新信（卡片上的按钮），否则全部去掉；邮件仍是未读
    fn ack(&mut self, mail: Option<(i64, u32)>, cx: &mut Context<Self>) {
        let _ = self.db.clear_fresh(mail);
        self.reload_accounts(cx);
        self.load(false, cx);
    }

    fn toggle_folders(&mut self, cx: &mut Context<Self>) {
        self.show_folders = !self.show_folders;
        let _ = self.db.set_setting("panel", if self.show_folders { "1" } else { "0" });
        cx.notify();
    }

    /// 当前视图从哪些文件夹里取、按什么筛
    fn scope(&self) -> (Vec<i64>, u8) {
        let inboxes = || self.accounts.iter().filter_map(|a| Some(a.inbox()?.0.id)).collect();
        match self.view {
            View::Inboxes => (inboxes(), 0),
            View::Fresh => (inboxes(), store::FRESH),
            View::Starred => (self.starred_folders(), store::STARRED),
            View::Folder(_, folder) => (vec![folder], 0),
        }
    }

    /// 全部星标取哪些文件夹：有“已加星标”的账号（Gmail）取它；其他账号取所有邮件、垃圾邮件、已删除以外的。
    /// Gmail 一封星标信同时在收件箱、已加星标、所有邮件和标签里，全取会重复
    fn starred_folders(&self) -> Vec<i64> {
        self.accounts
            .iter()
            .flat_map(|a| {
                let flagged = a.folders.iter().find(|f| f.0.role.as_deref() == Some("flagged")).map(|f| f.0.id);
                let rest = a.folders.iter().filter(move |f| flagged.is_none() && !matches!(f.0.role.as_deref(), Some("all" | "junk" | "trash")));
                flagged.into_iter().chain(rest.map(|f| f.0.id))
            })
            .collect()
    }

    /// 列表从哪些文件夹里取、按什么筛：搜索框有字且按全部邮箱搜时是全部文件夹，否则是当前视图
    fn sources(&self, cx: &App) -> (Vec<i64>, u8) {
        if self.search_all && !self.query.read(cx).value().trim().is_empty() { (self.search_folders(), 0) } else { self.scope() }
    }

    /// 在后台线程另开连接读邮件头，大文件夹不卡界面：搜索框有字时读搜到的，否则读当前视图；再叠上列表顶部的筛选。
    /// `keep_open`：同步后重读同一个列表时为 true，打开着的那封不再符合（待看新信视图、未读筛选里打开就不符合了）也留着它的行，
    /// 读着时还能对它操作
    fn load(&mut self, keep_open: bool, cx: &mut Context<Self>) {
        let query = self.query.read(cx).value().to_string();
        let (folders, only) = self.sources(cx);
        self.mixed = folders.len() > 1 || !matches!(self.view, View::Folder(..));
        let (view, filter, path) = (self.view, self.filter, self.path.clone());
        self.load = cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    let db = Store::open(&path)?;
                    let words: Vec<&str> = query.split_whitespace().collect();
                    let headers = db.list(&folders, only | filter, &words)?;
                    // 未读数不看筛选，筛到星标、附件时也照样显示
                    db.count(&folders, only | store::UNREAD, &words).map(|n| (headers, n))
                })
                .await;
            let _ = this.update(cx, |v, cx| {
                if v.view != view || v.filter != filter {
                    return;
                }
                let (mut headers, unread) = loaded.unwrap_or_default();
                if keep_open
                    && let Some(r) = &v.reading
                    && !headers.iter().any(|h| h.folder == r.folder && h.uid == r.uid)
                    && let Some(i) = v.headers.iter().position(|h| h.folder == r.folder && h.uid == r.uid)
                {
                    let h = v.headers.swap_remove(i);
                    headers.insert(headers.partition_point(|x| x.date > h.date), h);
                }
                (v.headers, v.unread) = (headers, unread);
                // 选中的邮件不在新列表里了（搜索词改了、被移走）就不再算选中
                if !v.picked.is_empty() {
                    let shown: HashSet<u32> = v.headers.iter().filter(|h| h.folder == v.picked_in.1).map(|h| h.uid).collect();
                    v.picked.retain(|u| shown.contains(u));
                }
                if let Some((f, uid)) = v.goto.take()
                    && v.headers.iter().any(|h| h.folder == f && h.uid == uid)
                {
                    v.click(f, uid, Modifiers::default(), cx);
                }
                cx.notify();
            });
        });
    }

    /// 搜索框改了：清空时马上回到文件夹列表，否则停顿一会儿再搜，不每打一个字都搜
    fn search_later(&mut self, cx: &mut Context<Self>) {
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        if self.query.read(cx).value().trim().is_empty() {
            self.search = Task::ready(());
            return self.load(false, cx);
        }
        self.search = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(300)).await;
            let _ = this.update(cx, |v, cx| v.load(false, cx));
        });
    }

    /// 按全部文件夹搜时搜哪些：有“所有邮件”的账号（Gmail）只搜它和垃圾邮件、已删除，每封只出现一次；其他账号搜全部
    fn search_folders(&self) -> Vec<i64> {
        self.accounts
            .iter()
            .flat_map(|a| {
                let gmail = a.folders.iter().any(|f| f.0.role.as_deref() == Some("all"));
                a.folders.iter().filter(move |f| !gmail || matches!(f.0.role.as_deref(), Some("all" | "junk" | "trash"))).map(|f| f.0.id)
            })
            .collect()
    }

    fn folder(&self, account: i64, folder: i64) -> Option<Folder> {
        let a = self.accounts.iter().find(|a| a.acc.id == account)?;
        Some(a.folders.iter().find(|f| f.0.id == folder)?.0.clone())
    }

    /// 文件夹所属的账号和文件夹本身
    fn locate(&self, folder: i64) -> Option<(&Acct, &Folder)> {
        self.accounts.iter().find_map(|a| Some((a, &a.folders.iter().find(|f| f.0.id == folder)?.0)))
    }

    /// 选中的邮件里有没有这封
    fn is_picked(&self, h: &Header) -> bool {
        h.folder == self.picked_in.1 && self.picked.contains(&h.uid)
    }

    /// 聚合视图里行尾的账号短名：域名第一段（gmail、outlook），和别的账号重了就用 @ 前面的部分
    fn short_name(&self, email: &str) -> String {
        let label = |e: &str| e.split_once('@').map(|(user, domain)| (user.to_string(), domain.split('.').next().unwrap_or_default().to_string()));
        let Some((user, domain)) = label(email) else { return email.to_string() };
        let same = self.accounts.iter().filter(|a| label(&a.acc.email).is_some_and(|l| l.1 == domain)).count();
        if same > 1 || domain.is_empty() { user } else { domain }
    }

    /// 打开一封：取正文，再标已读（写回服务器排在取正文后面）
    fn open(&mut self, account: i64, folder: i64, uid: u32, cx: &mut Context<Self>) {
        let Some(f) = self.folder(account, folder) else { return };
        let Some(h) = self.headers.iter().find(|h| h.folder == folder && h.uid == uid) else { return };
        let trusted = self.db.images_allowed(&h.from_addr).unwrap_or(false);
        self.reading = Some(Reading::new(account, folder, uid, h.date, h.subject.clone(), from_text(h).to_string(), h.from_addr.clone(), trusted));
        let _ = self.cmd.unbounded_send(Cmd::Body { account, folder: f, uid });
        self.mark((account, folder), store::SEEN, true, &[uid], cx);
        cx.notify();
    }

    /// 点一行：直接点选中并打开这封，是草稿就接着写；Ctrl 点增减一封、Shift 点从上次点的那封选到这封，都不打开。
    /// 只能在同一个文件夹里多选，点了别的文件夹的邮件就从它重新选起
    fn click(&mut self, folder: i64, uid: u32, m: Modifiers, cx: &mut Context<Self>) {
        let Some((account, drafts)) = self.locate(folder).map(|(a, f)| (a.acc.id, f.role.as_deref() == Some("drafts"))) else { return };
        if self.picked_in != (account, folder) {
            (self.picked, self.anchor, self.picked_in) = (HashSet::new(), None, (account, folder));
        }
        let index = |uid| self.headers.iter().position(|h| h.folder == folder && h.uid == uid);
        if m.shift
            && let Some((a, b)) = self.anchor.and_then(index).zip(index(uid))
        {
            self.picked = self.headers[a.min(b)..=a.max(b)].iter().filter(|h| h.folder == folder).map(|h| h.uid).collect();
        } else if m.secondary() || m.shift {
            if !self.picked.remove(&uid) {
                self.picked.insert(uid);
            }
            self.anchor = Some(uid);
        } else {
            (self.picked, self.anchor) = (HashSet::from([uid]), Some(uid));
            self.edit = drafts.then_some((folder, uid));
            return self.open(account, folder, uid, cx);
        }
        self.reading = None;
        cx.notify();
    }

    /// 给文件夹里的这些邮件设上 / 去掉标记：先改本地（已经是这个状态的跳过），再让引擎写回服务器。
    /// 不在列表里的也改（新信卡片上的那封）
    fn mark(&mut self, (account, folder): (i64, i64), flag: u8, on: bool, uids: &[u32], cx: &mut Context<Self>) {
        let Some(f) = self.folder(account, folder) else { return };
        let changed: HashSet<u32> = match self.db.mark(folder, uids, flag, on) {
            Ok(changed) if !changed.is_empty() => changed.into_iter().collect(),
            _ => return,
        };
        // 列表里和目标相反的行翻过来；标成已读的和库里一样不再算待看新信
        let mut n = 0;
        for h in self.headers.iter_mut().filter(|h| h.folder == folder && changed.contains(&h.uid) && (h.flags & flag != 0) != on) {
            h.flags ^= flag;
            h.fresh &= h.flags & store::SEEN == 0;
            n += 1;
        }
        if flag == store::SEEN {
            self.unread = if on { self.unread.saturating_sub(n) } else { self.unread + n };
        }
        let _ = self.cmd.unbounded_send(Cmd::Flush { account, folder: f });
        self.reload_folders(account, cx);
        // 改了的信有的不在列表行里（卡片上的那封、过期的行）：列表的未读数重读
        if n < changed.len() as u32 && self.sources(cx).0.contains(&folder) {
            self.load(true, cx);
        }
        cx.notify();
    }

    /// 列表里的未读全部标已读，按所在文件夹分别写回
    fn mark_all_read(&mut self, cx: &mut Context<Self>) {
        let mut unread: HashMap<i64, Vec<u32>> = HashMap::new();
        for h in self.headers.iter().filter(|h| h.flags & store::SEEN == 0) {
            unread.entry(h.folder).or_default().push(h.uid);
        }
        for (folder, uids) in unread {
            if let Some(account) = self.locate(folder).map(|(a, _)| a.acc.id) {
                self.mark((account, folder), store::SEEN, true, &uids, cx);
            }
        }
    }

    /// 账号里 `role` 用途的文件夹
    fn role_folder(&self, account: i64, role: &str) -> Option<Folder> {
        let a = self.accounts.iter().find(|a| a.acc.id == account)?;
        Some(a.folders.iter().find(|f| f.0.role.as_deref() == Some(role))?.0.clone())
    }

    /// 归档的去处：归档文件夹，没有就是所有邮件（Gmail 的归档即去掉当前标签）；邮件就在它里面时没有
    fn archive_to(&self, (account, folder): (i64, i64)) -> Option<Folder> {
        self.role_folder(account, "archive").or_else(|| self.role_folder(account, "all")).filter(|f| f.id != folder)
    }

    /// 对 `place`（账号，文件夹）里标记为 `flags` 的这些邮件能做的操作及其图标、文字
    fn acts(&self, place: (i64, i64), flags: impl Iterator<Item = u8>, t: &'static T) -> Vec<(Act, IconName, &'static str)> {
        let (mut unread, mut unstarred) = (false, false);
        for f in flags {
            unread |= f & store::SEEN == 0;
            unstarred |= f & store::FLAGGED == 0;
        }
        let star = if unstarred { (Act::Star(true), IconName::Star, t.star) } else { (Act::Star(false), IconName::StarOff, t.unstar) };
        let seen = if unread { (Act::Seen(true), IconName::MailOpen, t.mark_read) } else { (Act::Seen(false), IconName::Mail, t.mark_unread) };
        let archive = self.archive_to(place).map(|_| (Act::Archive, IconName::Archive, t.archive));
        [Some(star), archive, Some((Act::Delete, IconName::Trash, t.delete)), Some((Act::Move, IconName::FolderInput, t.move_to)), Some(seen)].into_iter().flatten().collect()
    }

    /// 选中邮件能做的操作；阅读区操作栏每帧都要
    fn picked_acts(&self, t: &'static T) -> Vec<(Act, IconName, &'static str)> {
        if self.picked.is_empty() {
            return Vec::new();
        }
        let picked = |h: &&Header| self.is_picked(h);
        let flags: Vec<u8> = match &self.reading {
            // 打开着的那封：列表按日期从新到旧排，二分找到同一时刻的几封，不必从头扫
            Some(r) => self.headers[self.headers.partition_point(|h| h.date > r.date)..].iter().take_while(|h| h.date == r.date).filter(picked).map(|h| h.flags).collect(),
            // 多选的多在列表前部，找齐就停
            None => self.headers.iter().filter(picked).take(self.picked.len()).map(|h| h.flags).collect(),
        };
        self.acts(self.picked_in, flags.into_iter(), t)
    }

    /// 对 `place`（账号，文件夹）里的这些邮件做操作
    fn act(&mut self, act: Act, place: (i64, i64), uids: Vec<u32>, window: &mut Window, cx: &mut Context<Self>) {
        let (account, folder) = place;
        let view = cx.entity().downgrade();
        match act {
            Act::Archive => {
                if let Some(to) = self.archive_to(place) {
                    self.move_uids(place, uids, Some(to), window, cx);
                }
            }
            // 移到已删除；已经在已删除里，或账号没有已删除文件夹，就彻底删除，先确认
            Act::Delete => match self.role_folder(account, "trash").filter(|f| f.id != folder) {
                Some(trash) => self.move_uids(place, uids, Some(trash), window, cx),
                None => window.open_dialog(cx, move |dialog, _, cx| delete_dialog(place, &uids, &view, dialog, cx)),
            },
            Act::Move => {
                let Some(a) = self.accounts.iter().find(|a| a.acc.id == account) else { return };
                let folders: Vec<Folder> = a.folders.iter().map(|f| f.0.clone()).filter(|f| f.id != folder).collect();
                window.open_dialog(cx, move |dialog, _, cx| move_dialog(&folders, place, &uids, &view, dialog, cx));
            }
            Act::Seen(on) | Act::Star(on) => {
                let flag = if matches!(act, Act::Seen(_)) { store::SEEN } else { store::FLAGGED };
                self.mark(place, flag, on, &uids, cx);
            }
        }
    }

    /// 对选中的邮件做操作：阅读区操作栏和右键菜单
    fn act_picked(&mut self, act: Act, window: &mut Window, cx: &mut Context<Self>) {
        let uids = self.picked.iter().copied().collect();
        self.act(act, self.picked_in, uids, window, cx);
    }

    /// 把文件夹里的这些邮件移到 `to`，None 为彻底删除：先从本地删掉，再让引擎在服务器上移。账号没连上时不动
    fn move_uids(&mut self, (account, folder): (i64, i64), uids: Vec<u32>, to: Option<Folder>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(f) = self.folder(account, folder) else { return };
        if self.accounts.iter().any(|a| a.acc.id == account && a.error.is_some()) {
            return window.push_notification(Notification::error(t(cx).offline), cx);
        }
        if uids.is_empty() || self.db.remove(folder, &uids).is_err() {
            return;
        }
        let gone: HashSet<u32> = uids.iter().copied().collect();
        let mut unread = 0;
        self.headers.retain(|h| {
            let keep = h.folder != folder || !gone.contains(&h.uid);
            unread += u32::from(!keep && h.flags & store::SEEN == 0);
            keep
        });
        self.unread = self.unread.saturating_sub(unread);
        if self.reading.as_ref().is_some_and(|r| r.folder == folder && gone.contains(&r.uid)) {
            self.reading = None;
        }
        if self.picked_in.1 == folder {
            self.picked.retain(|u| !gone.contains(u));
            self.anchor = self.anchor.filter(|u| !gone.contains(u));
        }
        let _ = self.cmd.unbounded_send(Cmd::Move { account, folder: f, uids, to });
        self.reload_folders(account, cx);
        cx.notify();
    }

    fn on_engine(&mut self, e: Event, window: &mut Window, cx: &mut Context<Self>) {
        let t = t(cx);
        match e {
            Event::Folders(account) => {
                if let Some(a) = self.accounts.iter_mut().find(|a| a.acc.id == account) {
                    (a.error, a.expired) = (None, false);
                }
                self.reload_folders(account, cx);
                // 新加的账号刚列出文件夹：单账号视图换到它的收件箱
                if self.view == View::Folder(account, 0) {
                    self.select(self.inbox_view(account), cx);
                }
            }
            Event::Changed { account, folder } => {
                self.reload_folders(account, cx);
                self.notify_new(account, folder, window, cx);
                if self.sources(cx).0.contains(&folder) {
                    self.load(true, cx);
                }
            }
            Event::Body { folder, uid, msg } => {
                let Some(r) = self.reading.as_mut().filter(|r| r.folder == folder && r.uid == uid) else { return };
                match msg {
                    Ok(m) => {
                        r.shown(&m);
                        let account = r.account;
                        *self.current.borrow_mut() = Some(m);
                        self.show();
                        if self.edit.take_if(|e| *e == (folder, uid)).is_some() {
                            self.edit_draft(account, folder, uid, window, cx);
                        }
                    }
                    Err(BodyError::Gone) => r.body = Body::Failed(t.gone.into()),
                    Err(BodyError::Unparsable) => r.body = Body::Failed(t.unparsable.into()),
                    Err(BodyError::Offline) => r.body = Body::Failed(t.offline.into()),
                    Err(BodyError::Net(e)) => r.body = Body::Failed(format!("{}{e}", t.load_failed)),
                }
            }
            Event::Synced(account) => drop(self.refreshing.remove(&account)),
            Event::Error { account, msg } => {
                self.refreshing.remove(&account);
                match self.accounts.iter_mut().find(|a| a.acc.id == account) {
                    Some(a) => a.error = Some(msg),
                    None => eprintln!("{msg}"),
                }
            }
            Event::Expired(account) => {
                self.refreshing.remove(&account);
                if let Some(a) = self.accounts.iter_mut().find(|a| a.acc.id == account) {
                    (a.error, a.expired) = (Some(String::new()), true);
                }
            }
            Event::Browse(url) => self.browse(url, cx),
            Event::Added(Ok(account)) => {
                self.reload_accounts(cx);
                if self.form.take().is_some() && window.has_active_dialog(cx) {
                    window.close_dialog(cx);
                }
                self.select(self.inbox_view(account), cx);
            }
            Event::Failed(e) => window.push_notification(Notification::error(format!("{}{e}", t.action_failed)), cx),
            Event::Added(Err(e)) => {
                if let Some(f) = &self.form {
                    f.update(cx, |f, cx| {
                        (f.busy, f.error) = (false, Some(e));
                        cx.notify();
                    });
                }
            }
        }
        cx.notify();
    }

    /// 收件箱新到了待看新信（uid 比弹过的大的）：别的账号来的让“稍后”收起的横幅再出现；窗口不在前台时闪任务栏按钮，
    /// 系统不在全屏、演示或勿扰时每封弹一张卡片
    fn notify_new(&mut self, account: i64, folder: i64, window: &Window, cx: &mut App) {
        let Some(a) = self.accounts.iter().find(|a| a.acc.id == account) else { return };
        if a.inbox().is_none_or(|f| f.0.id != folder) {
            return;
        }
        let Some(after) = self.notified.get_mut(&folder) else { return };
        let new: Vec<&Header> = a.fresh.iter().filter(|h| h.uid > *after).collect();
        let Some(top) = new.iter().map(|h| h.uid).max() else { return };
        *after = top;
        if self.snoozed.is_some_and(|s| s != account) {
            self.snoozed = None;
        }
        if window.is_window_active() {
            return;
        }
        self.tray.flash();
        if cards::quiet() {
            return;
        }
        // 卡片按到达先后排：uid 小的先到
        let mut new = new;
        new.sort_by_key(|h| h.uid);
        let new = new.into_iter().map(|h| Card::new(account, a.acc.email.clone(), h.clone())).collect();
        Cards::push(&self.cards, new, cx);
    }

    fn on_tray(&mut self, e: tray::Event, window: &mut Window, cx: &mut Context<Self>) {
        match e {
            tray::Event::Open => self.bring_up(window),
            tray::Event::ToTray(on) => {
                let _ = self.db.set_setting("tray", if on { "1" } else { "0" });
            }
            tray::Event::Exit => {
                self.tray.remove();
                cx.quit();
            }
            tray::Event::Readd => {
                self.tray.add();
                self.tray.badge();
            }
        }
    }

    /// 卡片上的按钮：打开那封、标已读、已知晓，或打开待看新信视图
    fn on_card(&mut self, op: Op, window: &mut Window, cx: &mut Context<Self>) {
        match op {
            Op::Open(account, folder, uid) => {
                self.reveal(account, folder, Some(uid), window, cx);
                self.bring_up(window);
            }
            Op::Read(account, folder, uid) => self.mark((account, folder), store::SEEN, true, &[uid], cx),
            Op::Ack(folder, uid) => self.ack(Some((folder, uid)), cx),
            Op::All => {
                self.go(View::Fresh, window, cx);
                self.bring_up(window);
            }
        }
    }

    /// 显示主窗口并带到前台：从托盘藏着、缩在任务栏都行
    fn bring_up(&mut self, window: &mut Window) {
        tray::show(hwnd(window));
        self.tray.badge();
        window.activate_window();
    }

    fn on_webview(&mut self, e: webview::Event, window: &mut Window, cx: &mut Context<Self>) {
        match e {
            webview::Event::Refresh => self.refresh(cx),
            webview::Event::Ready(c) => {
                self.web = Some(c);
                if matches!(self.reading, Some(Reading { body: Body::Shown, .. })) {
                    self.show();
                }
            }
            webview::Event::Blocked(uri) => {
                eprintln!("blocked {uri}");
                if let Some(r) = &mut self.reading {
                    r.blocked.push(link::host(&uri).unwrap_or(uri));
                }
            }
            webview::Event::Link(n) => {
                let raw = self.current.borrow().as_ref().and_then(|m| m.body.links.get(n).cloned());
                let Some(raw) = raw else { return };
                // mailto: 链接直接写信；还没有账号时当普通链接，可以复制地址
                match smtp::mailto(&raw).filter(|_| !self.accounts.is_empty()) {
                    Some(mail) => self.compose(mail, window, cx),
                    None => {
                        let dlg = cx.new(|_| LinkDlg { link: link::clean(&raw), raw, busy: false, error: None });
                        let view = cx.entity().downgrade();
                        window.open_dialog(cx, move |dialog, _, cx| link_dialog(&dlg, &view, dialog, cx));
                    }
                }
            }
            webview::Event::Image(n, p) => self.image(n, p, cx),
        }
        cx.notify();
    }

    /// 让 WebView2 重新加载当前邮件
    fn show(&mut self) {
        self.seq += 1;
        if let Some(c) = &self.web {
            let _ = webview::show(c, self.seq);
        }
    }

    /// 远程图片：这次查看允许加载时经该账号的代理代取，否则回 404
    fn image(&mut self, n: usize, p: webview::Pending, cx: &mut Context<Self>) {
        let url = self.current.borrow().as_ref().and_then(|m| m.body.images.get(n).cloned());
        let acc = self.reading.as_ref().filter(|r| r.images).and_then(|r| self.accounts.iter().find(|a| a.acc.id == r.account));
        let (Some(url), Some(a)) = (url, acc) else { return p.reply(None) };
        let (reply, rx) = oneshot::channel();
        let _ = self.cmd.unbounded_send(Cmd::Image { url, proxy: a.acc.proxy.clone(), reply });
        cx.spawn(async move |_, _| p.reply(rx.await.ok().flatten())).detach();
    }

    /// 正在看的这封的第 `n` 个附件另存为：系统的存文件框，文件夹沿用上次的，同名由它问是否覆盖
    fn save_attachment(&mut self, n: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(a) = self.current.borrow().as_ref().and_then(|m| m.attachments.get(n).cloned()) else { return };
        let path = cx.prompt_for_new_path(Path::new(""), Some(&a.name));
        cx.spawn_in(window, async move |_, cx| {
            let Ok(Ok(Some(path))) = path.await else { return };
            let to = path.clone();
            let r = cx.background_spawn(async move { std::fs::write(to, a.data) }).await;
            let _ = cx.update(|window, cx| {
                let t = t(cx);
                let n = match r {
                    Ok(()) => Notification::success(format!("{}{}", t.saved, path.display())),
                    Err(e) => Notification::error(format!("{}{e}", t.save_failed)),
                };
                window.push_notification(n, cx);
            });
        })
        .detach();
    }

    /// 改这次查看是否加载远程图片；`trusted` 给定时同时改发件人名单
    fn set_images(&mut self, images: bool, trusted: Option<bool>, cx: &mut Context<Self>) {
        let Some(r) = &mut self.reading else { return };
        if let Some(trusted) = trusted {
            let _ = self.db.allow_images(&r.addr, trusted);
            r.trusted = trusted;
        }
        r.images = images;
        self.show();
        cx.notify();
    }

    fn set_browser(&mut self, setting: String, cx: &mut Context<Self>) {
        let _ = self.db.set_setting("browser", &setting);
        self.browser = setting;
        cx.notify();
    }

    /// AdsPower 环境的设置：环境 ID 和 API key（key 进凭据管理器，留空不改）
    fn open_adspower(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let t = t(cx);
        let id = browser::adspower(&self.browser).unwrap_or_default().to_string();
        let saved = cred::load(browser::KEY).is_ok();
        let id = cx.new(|cx| InputState::new(window, cx).default_value(id));
        let key = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder(if saved { t.key_saved } else { "" }));
        let dlg = cx.new(|_| AdsDlg { id, key, saved, error: None });
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| adspower_dialog(&dlg, &view, dialog, cx));
    }

    fn choose_browser(&mut self, cx: &mut Context<Self>) {
        let prompt = Some(t(cx).choose_browser.into());
        let paths = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = paths.await
                && let Some(exe) = paths.first()
            {
                let _ = this.update(cx, |v, cx| v.set_browser(exe.to_string_lossy().into_owned(), cx));
            }
        })
        .detach();
    }

    fn set_language(&mut self, t: &'static T, window: &mut Window, cx: &mut Context<Self>) {
        cx.set_global(Lang(t));
        self.tray.lang(t);
        self.query.update(cx, |q, cx| q.set_placeholder(t.search, window, cx));
        let _ = self.db.set_setting("language", t.code);
        cx.refresh_windows();
    }

    /// `account` 为 None 是添加账号，否则是该账号的设置
    fn open_form(&mut self, account: Option<Account>, window: &mut Window, cx: &mut Context<Self>) {
        let mut input = |placeholder: &str, value: &str, masked: bool| {
            let (placeholder, value) = (placeholder.to_string(), value.to_string());
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value).masked(masked))
        };
        let acc = account.clone().unwrap_or(Account { smtp_port: 465, ..Default::default() });
        let (email, secret) = (input("name@gmail.com", "", false), input("", "", true));
        let (host, port) = (input("imap.example.com", "", false), input("", "993", false));
        let (smtp_host, smtp_port) = (input("smtp.example.com", &acc.smtp_host, false), input("", &acc.smtp_port.to_string(), false));
        let (name, proxy) = (input("", &acc.name, false), input("127.0.0.1:7898", acc.proxy.as_deref().unwrap_or_default(), false));
        let form = cx.new(|_| Form { account, email, secret, host, port, smtp_host, smtp_port, name, proxy, busy: false, error: None });
        self.form = Some(form.clone());
        let view = cx.entity().downgrade();
        window.open_dialog(cx, move |dialog, _, cx| form_dialog(&form, &view, dialog, cx));
    }

    /// 添加账号，或保存账号设置；`relogin` 是 Outlook 账号设置里的重新登录，登录通过才连同设置一起存
    fn submit(&mut self, relogin: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.form.clone() else { return };
        let t = t(cx);
        let f = form.read(cx);
        let text = |e: &Entity<InputState>| e.read(cx).value().trim().to_string();
        let (email, host, port, proxy) = (text(&f.email), text(&f.host), text(&f.port), text(&f.proxy));
        let (name, smtp_host, smtp_port) = (text(&f.name), text(&f.smtp_host), text(&f.smtp_port).parse().unwrap_or(465));
        let secret = f.secret.read(cx).value().to_string();
        let proxy = Some(proxy).filter(|p| !p.is_empty());
        // 发信服务器留空按收信服务器推
        let smtp_host = |host: &str| if smtp_host.is_empty() { smtp::default_host(host) } else { smtp_host.clone() };
        if let Some(acc) = f.account.clone() {
            // 账号设置改代理、发信名字和发信服务器，按新设置重连
            let acc = Account { proxy, name, smtp_host: smtp_host(&acc.host), smtp_port, ..acc };
            if !relogin {
                let _ = self.db.add_account(&acc);
                let _ = self.cmd.unbounded_send(Cmd::Restart(acc.id));
                self.reload_accounts(cx);
                self.form = None;
                window.close_dialog(cx);
                return;
            }
            let _ = self.cmd.unbounded_send(Cmd::Add(acc, String::new()));
            return form.update(cx, |f, cx| {
                (f.busy, f.error) = (true, None);
                cx.notify();
            });
        }
        // Gmail、Outlook 的收信、发信服务器都是固定的
        let preset = imap::preset(&email);
        let host = preset.map(|p| p.0.to_string()).or(Some(host).filter(|h| !h.is_empty()));
        let error = host.is_none().then_some(t.need_server);
        if let Some(host) = host {
            let (smtp_host, smtp_port) = preset.map_or_else(|| (smtp_host(&host), smtp_port), |p| (p.1.into(), p.2));
            let acc = Account { id: 0, email, smtp_host, smtp_port, host, port: port.parse().unwrap_or(993), proxy, name };
            let _ = self.cmd.unbounded_send(Cmd::Add(acc, secret));
        }
        form.update(cx, |f, cx| {
            (f.busy, f.error) = (error.is_none(), error.map(Into::into));
            cx.notify();
        });
    }

    /// Outlook 登录：按“浏览器”菜单打开授权地址，登录页的网络即该浏览器（AdsPower 环境）的网络
    fn browse(&mut self, url: String, cx: &mut Context<Self>) {
        let Some(id) = browser::adspower(&self.browser).map(str::to_string) else {
            return self.browse_failed(browser::open(&url, &self.browser), cx);
        };
        // AdsPower 可能要先启动环境，放到后台等
        let task = cx.background_spawn(async move { browser::open_adspower(&url, &id) });
        cx.spawn(async move |this, cx| {
            let r = task.await;
            let _ = this.update(cx, |v, cx| v.browse_failed(r, cx));
        })
        .detach();
    }

    /// 浏览器打不开就放弃这次登录，原因显示在对话框里
    fn browse_failed(&mut self, r: Result<(), String>, cx: &mut Context<Self>) {
        let (Err(e), Some(form)) = (r, &self.form) else { return };
        let _ = self.cmd.unbounded_send(Cmd::Cancel);
        form.update(cx, |f, cx| {
            (f.busy, f.error) = (false, Some(format!("{}{e}", t(cx).open_failed)));
            cx.notify();
        });
    }

    /// 顶栏：写邮件、刷新、搜索（内带范围切换），右边待看新信入口、深浅色、浏览器、语言
    fn top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = t(cx);
        let view = cx.entity().downgrade();
        let fresh = self.fresh_total();
        let compose = Button::new("compose").primary().small().icon(IconName::SquarePen).label(t.write).on_click(cx.listener(|v, _, window, cx| v.compose(Mail::default(), window, cx)));
        let refresh = Button::new("refresh")
            .outline()
            .small()
            .icon(IconName::RefreshCw)
            .label(t.refresh_short)
            .loading(!self.refreshing.is_empty())
            .tooltip(t.refresh)
            .on_click(cx.listener(|v, _, _, cx| v.refresh(cx)));
        let scope = Button::new("scope")
            .ghost()
            .xsmall()
            .label(if self.search_all { t.everywhere } else { t.this_folder })
            .tooltip(t.search_scope)
            .on_click(cx.listener(|v, _, _, cx| {
                v.search_all = !v.search_all;
                v.scroll.scroll_to_item(0, ScrollStrategy::Top);
                v.load(false, cx);
            }));
        let (icon, label) = match self.mode {
            None => (IconName::SunMoon, t.system_theme),
            Some(false) => (IconName::Sun, t.light),
            Some(true) => (IconName::Moon, t.dark),
        };
        let appearance = Button::new("theme").ghost().small().icon(icon).label(label).tooltip(t.appearance).dropdown_menu({
            let (view, mode) = (view.clone(), self.mode);
            move |menu, _, _| {
                [(None, t.system_theme), (Some(false), t.light), (Some(true), t.dark)].into_iter().fold(menu, |menu, (m, label)| {
                    let view = view.clone();
                    menu.item(PopupMenuItem::new(label).checked(mode == m).on_click(move |_, window, cx| {
                        let _ = view.update(cx, |v, cx| v.set_mode(m, window, cx));
                    }))
                })
            }
        });
        let browser = Button::new("browser").ghost().small().icon(IconName::Globe).tooltip(t.browser).dropdown_menu({
            let view = view.clone();
            // 选中的程序或 AdsPower 环境，打勾显示在“系统默认”下面
            let current = match browser::adspower(&self.browser) {
                Some(id) => format!("AdsPower {id}"),
                None => std::path::Path::new(&self.browser).file_name().map_or(String::new(), |n| n.to_string_lossy().into_owned()),
            };
            move |menu, _, _| {
                let (default, choose, ads) = (view.clone(), view.clone(), view.clone());
                menu.item(PopupMenuItem::new(t.system_browser).checked(current.is_empty()).on_click(move |_, _, cx| {
                    let _ = default.update(cx, |v, cx| v.set_browser(String::new(), cx));
                }))
                .when(!current.is_empty(), |m| m.item(PopupMenuItem::new(current.clone()).checked(true)))
                .item(PopupMenuItem::new(t.choose_browser).on_click(move |_, _, cx| {
                    let _ = choose.update(cx, |v, cx| v.choose_browser(cx));
                }))
                .item(PopupMenuItem::new(t.adspower).on_click(move |_, window, cx| {
                    let _ = ads.update(cx, |v, cx| v.open_adspower(window, cx));
                }))
            }
        });
        let language = Button::new("language").ghost().small().icon(IconName::Languages).tooltip(t.language).dropdown_menu(move |menu, _, _| {
            let item = |lang: &'static T, label: &'static str| {
                let view = view.clone();
                PopupMenuItem::new(label).checked(t.code == lang.code).on_click(move |_, window, cx| {
                    let _ = view.update(cx, |v, cx| v.set_language(lang, window, cx));
                })
            };
            // 选项文字固定，不随界面语言变
            menu.item(item(&ZH, "中文/Chinese")).item(item(&EN, "English"))
        });
        let theme = cx.theme();
        // 有待看新信时红框红字带封数，没有时和旁边的按钮一样
        let fresh_entry = h_flex()
            .id("fresh-entry")
            .flex_none()
            .h(px(28.))
            .px_2p5()
            .gap_1p5()
            .rounded(R_MD)
            .cursor_pointer()
            .when(fresh > 0, |d| {
                d.border_1()
                    .border_color(theme.danger.opacity(0.5))
                    .bg(theme.danger.opacity(0.08))
                    .text_color(theme.danger)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(div().size(px(6.)).rounded_full().bg(theme.danger))
            })
            .when(fresh == 0, |d| d.hover(|d| d.bg(theme.list_hover)))
            .child(if fresh > 0 { format!("{} {fresh}", t.fresh) } else { t.fresh.to_string() })
            .on_click(cx.listener(|v, _, window, cx| v.go(View::Fresh, window, cx)));
        h_flex()
            .flex_none()
            .h(px(46.))
            .px_3()
            .gap_2()
            .bg(theme.background)
            .border_b_1()
            .border_color(theme.border)
            .child(compose)
            .child(refresh)
            .child(div().flex_1().max_w(px(560.)).child(Input::new(&self.query).small().prefix(Icon::new(IconName::Search).small()).suffix(scope).cleanable(true)))
            .child(div().flex_1())
            .child(fresh_entry)
            .child(appearance)
            .child(browser)
            .child(language)
    }

    /// 新信横幅：聚合视图里列出各账号的待看新信数；单账号视图里只在其他账号有待看新信时出现，写最新的那封
    fn banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let t = t(cx);
        let (tag, text, go, done) = match self.view {
            View::Folder(account, _) if self.snoozed == Some(account) => return None,
            View::Folder(account, _) => {
                let (a, h) = self.accounts.iter().filter(|a| a.acc.id != account).filter_map(|a| Some((a, a.fresh.first()?))).max_by_key(|(_, h)| h.date)?;
                let text = format!("{}{} — {}", t.other_mail.replace("{email}", &a.acc.email), from_text(h), subject_text(t, h));
                let (id, folder, uid) = (a.acc.id, h.folder, h.uid);
                let go = Button::new("go-there").link().xsmall().label(t.go_there).on_click(cx.listener(move |v, _, window, cx| v.reveal(id, folder, Some(uid), window, cx)));
                let later = Button::new("later").outline().xsmall().label(t.later).on_click(cx.listener(move |v, _, _, cx| {
                    v.snoozed = Some(account);
                    cx.notify();
                }));
                (t.other_account, text, Some(go), later)
            }
            _ => {
                let counts: Vec<String> =
                    self.accounts.iter().filter(|a| !a.fresh.is_empty()).map(|a| t.fresh_count.replace("{email}", &a.acc.email).replace("{n}", &a.fresh.len().to_string())).collect();
                if counts.is_empty() {
                    return None;
                }
                let go = (self.view != View::Fresh).then(|| Button::new("only-fresh").link().xsmall().label(t.only_fresh).on_click(cx.listener(|v, _, window, cx| v.go(View::Fresh, window, cx))));
                let ack = Button::new("ack-all").outline().xsmall().label(t.ack_all).on_click(cx.listener(|v, _, _, cx| v.ack(None, cx)));
                (t.arrived, t.fresh_in.replace("{list}", &counts.join(t.sep)), go, ack)
            }
        };
        let theme = cx.theme();
        // 账号多了一行放不下，悬停看全文
        let full = text.clone();
        let text = div().id("banner-text").flex_1().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(text).tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx));
        Some(
            h_flex()
                .flex_none()
                .h(px(34.))
                .px_3()
                .gap_3()
                // 窗口底是透明的（WebView2 要透出来），半透明的红要先叠在内容区底色上
                .bg(theme.background.blend(theme.danger.opacity(0.08)))
                .border_b_1()
                .border_color(theme.danger.opacity(0.3))
                .child(red_tag(tag, theme))
                .child(text)
                .children(go)
                .child(done)
                .into_any_element(),
        )
    }

    /// 最左的账号轨道，不随列表滚动：所有收件箱、待看新信两个入口，各账号的头像（拖动排序），添加账号
    fn rail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (t, theme) = (t(cx), cx.theme());
        let fresh = self.fresh_total();
        let unread = self.unread_total();
        // 40px 的格子，选中时底色同内容区、带细框
        let cell = |id: ElementId, selected: bool| {
            div()
                .id(id)
                .relative()
                .flex_none()
                .size(px(40.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(R_LG)
                .cursor_pointer()
                .when(selected, |d| d.bg(theme.background).border_1().border_color(theme.border))
                .when(!selected, |d| d.hover(|d| d.bg(theme.list_hover)))
        };
        let tip = |s: String| move |window: &mut Window, cx: &mut App| Tooltip::new(s.clone()).build(window, cx);
        let inboxes = cell("rail-inboxes".into(), matches!(self.view, View::Inboxes | View::Starred))
            .child(Icon::new(IconName::Inbox).text_color(theme.foreground))
            .children(count_badge(fresh, unread, theme))
            .tooltip(tip(t.all_inboxes.into()))
            .on_click(cx.listener(|v, _, window, cx| v.go(View::Inboxes, window, cx)));
        let bell = cell("rail-fresh".into(), self.view == View::Fresh)
            .child(Icon::new(IconName::Bell).text_color(theme.foreground))
            .tooltip(tip(t.fresh.into()))
            .on_click(cx.listener(|v, _, window, cx| v.go(View::Fresh, window, cx)));
        let target = theme.list_active;
        let accounts = self.accounts.iter().map(|a| {
            let id = a.acc.id;
            let selected = self.view_account() == Some(id);
            let dragged = DraggedAccount { id, email: a.acc.email.clone().into() };
            h_flex()
                .flex_none()
                .w_full()
                .justify_center()
                .relative()
                // 有待看新信：左边一条亮红竖条
                .when(!a.fresh.is_empty(), |d| d.child(div().absolute().left_0().top(px(8.)).bottom(px(8.)).w(px(3.)).bg(theme.danger)))
                .child(
                    cell(("rail-account", id as usize).into(), selected)
                        .child(initial(&a.acc.email, hue(id), 32., R_MD))
                        .children(count_badge(a.fresh.len(), a.inbox().map_or(0, |f| f.1), theme))
                        // 断线或授权失效：右下角橙点
                        .when(a.error.is_some(), |d| {
                            d.child(div().absolute().right(px(1.)).bottom(px(1.)).size(px(10.)).rounded_full().border_2().border_color(theme.sidebar).bg(theme.warning))
                        })
                        .tooltip(tip(format!("{}\n{}", a.acc.email, status_text(t, a))))
                        // 拖到别的账号上松开就排到它的位置
                        .on_drag(dragged, |d, _, _, cx| cx.new(|_| d.clone()))
                        .drag_over::<DraggedAccount>(move |s, _, _, _| s.bg(target))
                        .on_drop(cx.listener(move |v, d: &DraggedAccount, _, cx| v.move_account(d.id, id, cx)))
                        .on_click(cx.listener(move |v, _, window, cx| v.go(v.inbox_view(id), window, cx))),
                )
        });
        let rule = || div().flex_none().w(px(28.)).h(px(1.)).my_1().bg(theme.border);
        v_flex()
            .flex_none()
            .w(px(62.))
            .h_full()
            .py_2()
            .gap_1()
            .items_center()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.border)
            .child(inboxes)
            .child(bell)
            .child(rule())
            // 上边留出头像右上角凸出的角标
            .child(v_flex().id("rail").flex_1().min_h_0().w_full().pt_1().gap_1().overflow_y_scroll().children(accounts))
            .child(rule())
            .child(
                cell("rail-add".into(), false)
                    .child(Icon::new(IconName::Plus).text_color(theme.muted_foreground))
                    .tooltip(tip(t.add_account.into()))
                    .on_click(cx.listener(|v, _, window, cx| v.open_form(None, window, cx))),
            )
    }

    /// 文件夹栏：聚合视图时是快捷视图和各账号收件箱的汇总，单账号视图时是该账号的状态和文件夹
    fn folders(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (t, theme) = (t(cx), cx.theme());
        // 一行：打头的图标或色块，名字，后面由调用处接上数字
        let row = |id: ElementId, lead: AnyElement, label: String, selected: bool| {
            h_flex()
                .id(id)
                .flex_none()
                .h(px(30.))
                .mx_2()
                .px_2()
                .gap_2()
                .rounded(R_MD)
                .cursor_pointer()
                .when(selected, |d| d.bg(theme.list_active).font_weight(FontWeight::SEMIBOLD))
                .when(!selected, |d| d.hover(|d| d.bg(theme.list_hover)))
                .child(lead)
                .child(div().flex_1().min_w_0().truncate().child(label))
        };
        let icon = |name: IconName, selected: bool| Icon::new(name).small().text_color(if selected { theme.foreground } else { theme.muted_foreground }).into_any_element();
        let section = |s: String| div().flex_none().px_4().pt_3().pb_1().text_xs().text_color(theme.muted_foreground).child(s);
        let hide = || Button::new("hide-folders").ghost().xsmall().icon(IconName::PanelLeftClose).tooltip(t.hide_folders).on_click(cx.listener(|v, _, _, cx| v.toggle_folders(cx)));
        let body = match self.view {
            View::Folder(account, selected) => {
                let a = self.accounts.iter().find(|a| a.acc.id == account);
                a.map(|a| {
                    let acc = a.acc.clone();
                    let ok = a.error.is_none();
                    let head = v_flex()
                        .flex_none()
                        .pl_4()
                        .pr_2()
                        .pt_2()
                        .pb_2()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .gap_1p5()
                                .child(div().flex_none().size(px(7.)).rounded_full().bg(if ok { theme.success } else { theme.warning }))
                                .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(a.acc.email.clone()))
                                .child(
                                    Button::new("settings")
                                        .ghost()
                                        .xsmall()
                                        .icon(IconName::Settings)
                                        .tooltip(t.account_settings)
                                        .on_click(cx.listener(move |v, _, window, cx| v.open_form(Some(acc.clone()), window, cx))),
                                )
                                .child(hide()),
                        )
                        .child(div().text_xs().text_color(if ok && a.acc.proxy.is_some() { theme.muted_foreground } else { theme.warning }).child(status_text(t, a)));
                    let folder = |(f, unread): &(Folder, u32)| {
                        let fid = f.id;
                        let fresh = if f.role.as_deref() == Some("inbox") { a.fresh.len() } else { 0 };
                        row(("folder", fid as usize).into(), icon(folder_icon(f), fid == selected), folder_label(t, f), fid == selected)
                            .when(fresh > 0, |d| d.child(fresh_badge(fresh, theme)))
                            .when(*unread > 0, |d| d.child(count(*unread, theme)))
                            .on_click(cx.listener(move |v, _, window, cx| v.go(View::Folder(account, fid), window, cx)))
                    };
                    let (system, custom): (Vec<_>, Vec<_>) = a.folders.iter().partition(|f| f.0.role.is_some());
                    v_flex()
                        .gap_0p5()
                        .child(head)
                        .children(system.into_iter().map(&folder))
                        .when(!custom.is_empty(), |d| d.child(section(t.custom_folders.into())).children(custom.into_iter().map(&folder)))
                        .into_any_element()
                })
            }
            _ => None,
        };
        let body = body.unwrap_or_else(|| {
            let fresh = self.fresh_total();
            let unread = self.unread_total();
            let quick = [
                ("view-inboxes", View::Inboxes, IconName::Inbox, t.all_inboxes),
                ("view-fresh", View::Fresh, IconName::Bell, t.fresh),
                ("view-starred", View::Starred, IconName::Star, t.all_starred),
            ]
            .map(|(id, view, name, label)| {
                row(id.into(), icon(name, self.view == view), label.into(), self.view == view)
                    .when(view == View::Inboxes && unread > 0, |d| d.child(count(unread, theme)))
                    .when(view == View::Fresh && fresh > 0, |d| d.child(fresh_badge(fresh, theme)))
                    .on_click(cx.listener(move |v, _, window, cx| v.go(view, window, cx)))
            });
            let inboxes = self.accounts.iter().map(|a| {
                let id = a.acc.id;
                let unread = a.inbox().map_or(0, |f| f.1);
                let dot = div().flex_none().size(px(8.)).rounded(px(2.)).bg(hue(id)).into_any_element();
                row(("inbox", id as usize).into(), dot, a.acc.email.clone(), false)
                    .when(!a.fresh.is_empty(), |d| d.child(fresh_badge(a.fresh.len(), theme)))
                    .when(a.error.is_some(), |d| d.child(div().flex_none().text_xs().text_color(theme.warning).child(if a.expired { t.expired_short } else { t.offline_short })))
                    .when(a.error.is_none() && unread > 0, |d| d.child(count(unread, theme)))
                    .on_click(cx.listener(move |v, _, window, cx| v.go(v.inbox_view(id), window, cx)))
            });
            v_flex()
                .gap_0p5()
                .child(h_flex().flex_none().h(px(40.)).pl_4().pr_2().child(div().flex_1().text_sm().font_weight(FontWeight::SEMIBOLD).child(t.all_inboxes)).child(hide()))
                .child(section(t.views.into()))
                .children(quick)
                .child(section(format!("{} ({})", t.account_inboxes, self.accounts.len())))
                .children(inboxes)
                .when(self.accounts.is_empty(), |d| d.child(div().px_4().py_1().text_color(theme.muted_foreground).child(t.no_accounts)))
                .into_any_element()
        });
        div().id("folders").flex_none().w(px(210.)).h_full().pb_2().bg(theme.sidebar).border_r_1().border_color(theme.border).overflow_y_scrollbar().child(body)
    }

    fn row(&self, i: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (t, theme) = (t(cx), cx.theme());
        let h = &self.headers[i];
        let (folder, uid) = (h.folder, h.uid);
        let unread = h.flags & store::SEEN == 0;
        let picked = self.is_picked(h);
        let view = cx.entity().downgrade();
        let place = self.locate(folder);
        let account = place.map_or(0, |(a, _)| a.acc.id);
        // 聚合视图里标出账号：左边一条账号色，行尾一个短标签，不在收件箱的再带上文件夹
        let tag = self.mixed.then_some(place).flatten().map(|(a, f)| {
            let short = self.short_name(&a.acc.email);
            if f.role.as_deref() == Some("inbox") { short } else { format!("{} · {short}", folder_label(t, f)) }
        });
        // 悬停时右上角浮出的快捷操作，只对这一封；只给鼠标下的这一行建，滚动时不多排版
        let quick = (self.hovered == Some(i)).then(|| self.acts((account, folder), [h.flags].into_iter(), t));
        let quick = quick.into_iter().flatten().filter(|a| !matches!(a.0, Act::Move)).map(|(act, icon, tip)| {
            div()
                .id(tip)
                .size(px(24.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(R_MD)
                .hover(|d| d.bg(theme.list_hover))
                .child(Icon::new(icon).small().text_color(theme.muted_foreground))
                .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
                .on_click(cx.listener(move |v, _, window, cx| {
                    cx.stop_propagation();
                    v.act(act, (account, folder), vec![uid], window, cx);
                }))
        });
        let semibold = |d: Div| d.font_weight(FontWeight::SEMIBOLD);
        h_flex()
            .id(("message", i))
            .relative()
            .w_full()
            .h(px(ROW))
            .pl(px(16.))
            .pr(px(18.))
            .gap_2p5()
            .border_b_1()
            .border_color(theme.border)
            .cursor_pointer()
            .when(picked, |d| d.bg(theme.list_active))
            .when(!picked, |d| d.when(h.fresh, |d| d.bg(theme.danger.opacity(0.05))).hover(|d| d.bg(theme.list_hover)))
            // 左边一条：选中为强调色，聚合视图里为账号色
            .when(picked || self.mixed, |d| d.child(div().absolute().left_0().top_0().bottom_0().w(px(3.)).bg(if picked { theme.primary } else { hue(account) })))
            .when(unread, |d| d.child(div().absolute().left(px(6.)).top(px(38.)).size(px(6.)).rounded_full().bg(theme.primary)))
            .child(initial(from_text(h), hue(name_hash(&h.from_addr)), 32., px(16.)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(div().min_w_0().truncate().font_family(DISPLAY).when(unread, semibold).child(from_text(h).to_string()))
                            .when(h.fresh, |d| d.child(red_tag(t.new_tag, theme)))
                            .child(
                                div()
                                    .flex_none()
                                    .ml_auto()
                                    .font_family(MONO)
                                    .text_xs()
                                    .text_color(if h.fresh { theme.danger } else { theme.muted_foreground })
                                    .when(h.fresh, semibold)
                                    .child(short_date(t, h.date)),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .child(div().flex_1().min_w_0().truncate().when(unread, semibold).child(subject_text(t, h)))
                            .when(h.attach, |d| d.child(Icon::new(IconName::Paperclip).xsmall().text_color(theme.muted_foreground)))
                            .when(h.flags & store::FLAGGED != 0, |d| d.child(Icon::new(IconName::StarFill).xsmall().text_color(theme.warning))),
                    )
                    .child(
                        h_flex()
                            .h(px(18.))
                            .gap_1p5()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            // 正文开头到边直接裁掉，不加省略号：加省略号时每次都要先排版全文再截，滚动明显变慢
                            .when(!h.snippet.is_empty(), |d| d.child(div().flex_1().min_w_0().overflow_hidden().whitespace_nowrap().child(h.snippet.clone())))
                            // 每行都有，只用一层：左边一小条账号色加短名
                            .children(tag.map(|s| div().flex_none().ml_auto().max_w(px(160.)).pl_1().border_l_2().border_color(hue(account)).truncate().child(s))),
                    ),
            )
            .when(self.hovered == Some(i), |d| {
                d.child(h_flex().absolute().top(px(8.)).right(px(14.)).p_0p5().gap_0p5().rounded(R_MD).border_1().border_color(theme.border).bg(theme.background).children(quick))
            })
            .on_hover(cx.listener(move |v, hovered: &bool, _, cx| {
                let now = if *hovered { Some(i) } else { v.hovered.filter(|&h| h != i) };
                if v.hovered != now {
                    v.hovered = now;
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |v, e: &ClickEvent, _, cx| v.click(folder, uid, e.modifiers(), cx)))
            // 右键没选中的行先选中它，是草稿也不接着写；菜单下一帧才建，那时已选好
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |v, _, _, cx| {
                    if !(v.picked_in.1 == folder && v.picked.contains(&uid)) {
                        v.click(folder, uid, Modifiers::none(), cx);
                        v.edit = None;
                    }
                }),
            )
            .context_menu(move |menu, _, cx| {
                let Some(view) = view.upgrade() else { return menu };
                // 菜单开着时正文藏起来（见 `menu` 字段），关掉时恢复
                let me = cx.weak_entity();
                let v = view.clone();
                cx.defer(move |cx| {
                    let Some(me) = me.upgrade() else { return };
                    v.update(cx, |v, cx| {
                        v.menu = Some(cx.subscribe(&me, |v, _, _: &DismissEvent, cx| {
                            v.menu = None;
                            cx.notify();
                        }));
                        cx.notify();
                    });
                });
                view.read(cx).picked_acts(t).into_iter().fold(menu, |menu, (act, icon, label)| {
                    let view = view.downgrade();
                    menu.item(PopupMenuItem::new(label).icon(icon).on_click(move |_, window, cx| {
                        let _ = view.update(cx, |v, cx| v.act_picked(act, window, cx));
                    }))
                })
            })
    }

    fn list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let searching = !self.query.read(cx).value().trim().is_empty();
        let (t, theme) = (t(cx), cx.theme());
        let tab = |id: &'static str, label: &'static str, filter: u8| {
            let on = self.filter == filter;
            h_flex()
                .id(id)
                .flex_none()
                .h(px(26.))
                .px_2()
                .gap_1()
                .rounded(R_MD)
                .cursor_pointer()
                .when(on, |d| d.bg(theme.list_active).font_weight(FontWeight::SEMIBOLD))
                .when(!on, |d| d.text_color(theme.muted_foreground).hover(|d| d.bg(theme.list_hover)))
                .child(label)
                .on_click(cx.listener(move |v, _, _, cx| v.set_filter(filter, cx)))
        };
        let unread = (self.unread > 0).then(|| div().font_family(MONO).text_xs().text_color(theme.link).child(self.unread.to_string()));
        // 搜索时不给：搜到的只是一部分
        let all_read = (!searching && self.unread > 0).then(|| {
            Button::new("all-read").ghost().xsmall().icon(IconName::CheckCheck).tooltip(t.mark_all_read).on_click(cx.listener(|v, _, _, cx| v.mark_all_read(cx)))
        });
        let head = h_flex()
            .flex_none()
            .h(px(40.))
            .px_2()
            .gap_1()
            .border_b_1()
            .border_color(theme.border)
            .when(!self.show_folders, |d| {
                d.child(Button::new("show-folders").ghost().xsmall().icon(IconName::PanelLeftOpen).tooltip(t.show_folders).on_click(cx.listener(|v, _, _, cx| v.toggle_folders(cx))))
            })
            .child(tab("tab-all", t.all, 0))
            .child(tab("tab-unread", t.unread, store::UNREAD).children(unread))
            .child(tab("tab-starred", t.flagged, store::STARRED))
            .child(tab("tab-attached", t.attached, store::ATTACHED))
            .child(div().flex_1())
            .child(div().flex_none().font_family(MONO).text_xs().text_color(theme.muted_foreground).child(format!("{}{}", self.headers.len(), t.messages)))
            .children(all_read);
        let rows = uniform_list(
            "messages",
            self.headers.len(),
            cx.processor(|v: &mut Self, range: Range<usize>, _, cx| range.map(|i| v.row(i, cx)).collect::<Vec<_>>()),
        )
        .track_scroll(&self.scroll)
        .size_full();
        let empty = match () {
            _ if !self.headers.is_empty() => None,
            _ if self.accounts.is_empty() => Some(t.no_accounts),
            _ if searching => Some(t.no_results),
            _ => Some(t.no_messages),
        };
        v_flex().size_full().bg(theme.background).child(head).child(
            div()
                .flex_1()
                .min_h_0()
                .relative()
                .when_some(empty, |d, s| d.p_3().text_color(theme.muted_foreground).child(s))
                .when(empty.is_none(), |d| d.child(rows).vertical_scrollbar(&self.scroll)),
        )
    }

    /// 阅读区顶部的操作栏：回复、全部回复、转发（正文到了才有），再接对选中邮件的操作。
    /// 宽度放不下文字时只显示图标，文字放进悬停提示
    fn toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let t = t(cx);
        let compact = self.bar.borrow().1;
        let button = |label: &'static str, icon: IconName| {
            let b = Button::new(label).ghost().small().icon(icon);
            if compact { b.tooltip(label) } else { b.label(label) }
        };
        let respond = self.reading.as_ref().filter(|r| r.account != 0 && matches!(r.body, Body::Shown)).map(|_| {
            [(Respond::Reply, IconName::Reply, t.reply), (Respond::ReplyAll, IconName::ReplyAll, t.reply_all), (Respond::Forward, IconName::Forward, t.forward)]
                .map(|(kind, icon, label)| button(label, icon).on_click(cx.listener(move |v, _, window, cx| v.respond(kind, window, cx))))
        });
        let acts = self.picked_acts(t);
        // 和第一个之后的子元素一一对应，分隔线为 None
        let labels: Vec<Option<&'static str>> =
            respond.iter().flat_map(|_| [Some(t.reply), Some(t.reply_all), Some(t.forward), None]).chain(acts.iter().map(|a| Some(a.2))).collect();
        let buttons = acts.into_iter().map(|(act, icon, label)| button(label, icon).on_click(cx.listener(move |v, _, window, cx| v.act_picked(act, window, cx))));
        let bar = self.bar.clone();
        // 第一个子元素铺满操作栏，量出它的宽度。带文字时记下各按钮的宽度；只显示图标时用记下的宽度算带文字要多宽，
        // 有没量过的按钮就先带文字画一帧量出来。放不放得下变了就再画一帧
        let measure = move |b: Vec<Bounds<Pixels>>, window: &mut Window, _: &mut App| {
            let (Some(own), Some(last)) = (b.first(), b.last()) else { return };
            if labels.is_empty() {
                return;
            }
            let mut bar = bar.borrow_mut();
            let (widths, compact) = &mut *bar;
            // 从操作栏左边到最后一个按钮，再加右边的留白 px_2
            let mut need = last.right() - own.left() + px(8.);
            for (label, r) in labels.iter().zip(&b[1..]) {
                let Some(label) = *label else { continue };
                if !*compact {
                    widths.insert(label, r.size.width);
                } else if let Some(w) = widths.get(label) {
                    need += *w - r.size.width;
                } else {
                    need = Pixels::ZERO;
                }
            }
            let fits = need <= own.size.width;
            if *compact == fits {
                *compact = !fits;
                window.request_animation_frame();
            }
        };
        let theme = cx.theme();
        h_flex()
            .flex_none()
            .h(px(38.))
            .px_2()
            .gap_0p5()
            .overflow_x_hidden()
            .bg(theme.background)
            .border_b_1()
            .border_color(theme.border)
            .child(div().absolute().inset_0())
            .when_some(respond, |d, r| d.children(r).child(div().flex_none().w(px(1.)).h(px(16.)).mx_1().bg(theme.border)))
            .children(buttons)
            .on_children_prepainted(measure)
    }

    fn reader(&self, show: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let remote = self.reading.as_ref().filter(|r| matches!(r.body, Body::Shown)).map(|r| self.remote(r, cx));
        let files = self.reading.as_ref().filter(|r| matches!(r.body, Body::Shown)).and_then(|_| self.files(cx));
        let toolbar = self.toolbar(cx);
        let (t, theme) = (t(cx), cx.theme());
        let (c, placed) = (self.web.clone(), self.placed.clone());
        // 每帧量出正文区的位置交给 WebView2；没有正文或开着对话框时藏起来，否则点击会落到正文上
        let place = move |b: Bounds<Pixels>, window: &mut Window, _: &mut App| {
            let Some(c) = &c else { return };
            let s = window.scale_factor();
            let px = |v: Pixels| (f32::from(v) * s).round() as i32;
            let r = RECT { left: px(b.origin.x), top: px(b.origin.y), right: px(b.origin.x + b.size.width), bottom: px(b.origin.y + b.size.height) };
            if placed.replace(Some((r, show))) != Some((r, show)) {
                let _ = unsafe { c.SetBounds(r) };
                let _ = unsafe { c.SetIsVisible(show) };
            }
        };
        let status = match &self.reading {
            None if !self.picked.is_empty() => format!("{}{}{}", t.picked, self.picked.len(), t.messages),
            None => t.no_selection.to_string(),
            Some(Reading { body: Body::Loading, .. }) => t.loading.to_string(),
            Some(Reading { body: Body::Failed(e), .. }) => e.clone(),
            Some(Reading { body: Body::Shown, .. }) => String::new(),
        };
        let head = self.reading.as_ref().map(|r| {
            let muted = |s: String| div().font_family(MONO).text_xs().text_color(theme.muted_foreground).child(s);
            // 名字和地址分开排；没有名字时 from 就是地址
            let name = r.from.strip_suffix(&format!(" <{}>", r.addr)).unwrap_or(&r.from).to_string();
            let date = DateTime::from_timestamp(r.date, 0).unwrap_or_default().with_timezone(&Local);
            let subject = if r.subject.is_empty() { t.no_subject.to_string() } else { r.subject.clone() };
            // 收到这封的账号和文件夹，多个邮箱时免得回错信
            let place = self.locate(r.folder).map(|(a, f)| {
                h_flex()
                    .flex_none()
                    .max_w(px(320.))
                    .gap_1p5()
                    .px_2()
                    .py_0p5()
                    .rounded(R_MD)
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .child(div().flex_none().size(px(7.)).rounded_full().bg(hue(a.acc.id)))
                    .child(div().min_w_0().truncate().child(format!("{} · {}", a.acc.email, folder_label(t, f))))
            });
            v_flex()
                .px_6()
                .pt_4()
                .pb_3()
                .gap_2()
                .bg(theme.background)
                .border_b_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .items_start()
                        .gap_3()
                        .child(div().flex_1().min_w_0().font_family(DISPLAY).text_xl().font_weight(FontWeight::SEMIBOLD).line_height(relative(1.3)).child(subject))
                        .children(place),
                )
                .child(
                    h_flex()
                        .gap_2p5()
                        .child(initial(&name, hue(name_hash(&r.addr)), 32., px(16.)))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .child(div().flex_none().max_w_1_2().truncate().font_family(DISPLAY).font_weight(FontWeight::SEMIBOLD).child(name.clone()))
                                        .child(muted(if r.addr.is_empty() || r.addr == name { String::new() } else { format!("<{}>", r.addr) }).min_w_0().truncate()),
                                )
                                .when(!r.to.is_empty(), |d| d.child(div().text_xs().text_color(theme.muted_foreground).truncate().child(format!("{}{}{}", t.to, t.colon, r.to)))),
                        )
                        .when(r.date > 0, |d| d.child(muted(date.format("%Y-%m-%d %H:%M").to_string()).flex_none())),
                )
                .children(files)
                .children(remote)
        });
        // gpui 的画面盖在子窗口之上，WebView2 显示时正文区不能画背景
        v_flex().size_full().child(toolbar).children(head).child(
            div()
                .flex_1()
                .relative()
                .when(!show, |d| d.bg(theme.background).p_4().text_color(theme.muted_foreground).child(status))
                .child(canvas(place, |_, _, _, _| {}).absolute().size_full()),
        )
    }

    /// 阅读区头部的附件，点一个另存为；没有附件时为 None
    fn files(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let cur = self.current.borrow();
        let list = &cur.as_ref()?.attachments;
        let theme = cx.theme();
        let chips: Vec<_> = list
            .iter()
            .enumerate()
            .map(|(i, a)| {
                chip(a, theme)
                    .id(("file", i))
                    .cursor_pointer()
                    .hover(|d| d.bg(theme.list_hover))
                    .on_click(cx.listener(move |v, _, window, cx| v.save_attachment(i, window, cx)))
            })
            .collect();
        (!chips.is_empty()).then(|| h_flex().gap_1().flex_wrap().children(chips).into_any_element())
    }

    /// 阅读区头部的远程资源提示条：拦下或已加载的域名，及加载图片的按钮
    fn remote(&self, r: &Reading, cx: &mut Context<Self>) -> AnyElement {
        let (t, theme) = (t(cx), cx.theme());
        let blocked = hosts_text(t, r.hosts.iter().filter(|_| !r.images).chain(&r.blocked));
        let loaded = hosts_text(t, r.hosts.iter().filter(|_| r.images));
        let (icon, color) = match (loaded.is_empty(), blocked.is_empty()) {
            (false, _) => (IconName::ShieldAlert, theme.warning),
            (true, false) => (IconName::ShieldBan, theme.primary),
            (true, true) => (IconName::ShieldCheck, theme.success),
        };
        let (bg, fg) = (theme.secondary, theme.muted_foreground);
        let mut lines: Vec<_> = [(t.loaded_from, loaded), (t.blocked_from, blocked)].into_iter().filter(|(_, h)| !h.is_empty()).map(|(l, h)| format!("{l}{h}")).collect();
        if lines.is_empty() {
            lines.push(t.no_remote.into());
        }
        let button = |id: &'static str, label: &'static str, images: bool, trusted: Option<bool>| {
            Button::new(id).link().xsmall().label(label).on_click(cx.listener(move |v, _, _, cx| v.set_images(images, trusted, cx)))
        };
        let trust = !r.addr.is_empty();
        h_flex()
            .gap_2()
            .px_2()
            .py_1()
            .rounded(R_MD)
            .bg(bg)
            .text_xs()
            .text_color(fg)
            .child(Icon::new(icon).small().text_color(color))
            .child(v_flex().flex_1().min_w_0().children(lines.into_iter().map(|s| div().child(s))))
            // 命令行打开的 .eml 不属于账号，不知道该走哪个代理，不给加载
            .when(r.account != 0 && !r.hosts.is_empty(), |d| {
                d.child(
                    h_flex()
                        .flex_none()
                        .gap_3()
                        .when(!r.images, |d| d.child(button("load-images", t.load_images, true, None)))
                        .when(trust && !r.trusted, |d| d.child(button("trust-sender", t.trust_sender, true, Some(true))))
                        .when(trust && r.trusted, |d| d.child(button("untrust-sender", t.untrust_sender, false, Some(false)))),
                )
            })
            .into_any_element()
    }
}

/// “域名 ×次数”列表，按首次出现的顺序
fn hosts_text<'a>(t: &T, hosts: impl Iterator<Item = &'a String>) -> String {
    let mut counts: Vec<(&str, usize)> = Vec::new();
    for h in hosts {
        match counts.iter_mut().find(|(x, _)| x == h) {
            Some(c) => c.1 += 1,
            None => counts.push((h, 1)),
        }
    }
    let items: Vec<_> = counts.iter().map(|(h, n)| if *n > 1 { format!("{h} ×{n}") } else { h.to_string() }).collect();
    items.join(t.sep)
}

/// 浏览器打开成功就关对话框，失败留着显示原因
fn opened(dlg: &Entity<LinkDlg>, r: Result<(), String>, window: &mut Window, cx: &mut App) {
    match r {
        Ok(()) => window.close_dialog(cx),
        Err(e) => dlg.update(cx, |d, cx| {
            (d.busy, d.error) = (false, Some(e));
            cx.notify();
        }),
    }
}

fn adspower_dialog(dlg: &Entity<AdsDlg>, view: &WeakEntity<MailPro>, dialog: Dialog, cx: &mut App) -> Dialog {
    let (t, theme) = (t(cx), cx.theme());
    let d = dlg.read(cx);
    let field = |label: &'static str, input: &Entity<InputState>| v_flex().gap_1().child(div().text_sm().child(label)).child(Input::new(input));
    let (dlg, view) = (dlg.clone(), view.clone());
    dialog
        .title(title(t.adspower.trim_end_matches('…')))
        .w(px(440.))
        .child(
            v_flex()
                .gap_3()
                .child(div().text_sm().line_height(relative(1.6)).text_color(theme.muted_foreground).child(t.adspower_hint))
                .child(field(t.profile_id, &d.id))
                .child(field("API key", &d.key))
                .when_some(d.error.clone(), |d, e| d.child(div().text_xs().text_color(theme.danger).child(e))),
        )
        .footer(
            h_flex()
                .justify_end()
                .gap_2()
                .child(Button::new("cancel").label(t.cancel).on_click(|_, window, cx| window.close_dialog(cx)))
                .child(Button::new("ok").primary().label(t.save).on_click(move |_, window, cx| {
                    let d = dlg.read(cx);
                    let (id, key) = (d.id.read(cx).value().trim().to_string(), d.key.read(cx).value().trim().to_string());
                    let error = if id.is_empty() {
                        Some(t.need_profile.to_string())
                    } else if key.is_empty() && !d.saved {
                        Some(t.need_key.to_string())
                    } else if key.is_empty() {
                        None
                    } else {
                        cred::save(browser::KEY, &key).err().map(|e| e.to_string())
                    };
                    if error.is_none() {
                        let _ = view.update(cx, |v, cx| v.set_browser(browser::adspower_setting(&id), cx));
                        return window.close_dialog(cx);
                    }
                    dlg.update(cx, |d, cx| {
                        d.error = error;
                        cx.notify();
                    });
                })),
        )
}

fn link_dialog(dlg: &Entity<LinkDlg>, view: &WeakEntity<MailPro>, dialog: Dialog, cx: &mut App) -> Dialog {
    let (t, theme) = (t(cx), cx.theme());
    let d = dlg.read(cx);
    let l = &d.link;
    let url = link::web(&l.url);
    // 清洗改过地址才给原地址；改得动说明原地址是正常的网页地址
    let original = (!l.unwrapped.is_empty() || !l.removed.is_empty()).then(|| link::web(&d.raw)).flatten();
    let text = url.clone().unwrap_or_else(|| d.raw.strip_prefix("mailto:").unwrap_or(&d.raw).to_string());
    let muted = |s: String| div().text_xs().text_color(theme.muted_foreground).line_clamp(3).child(s);
    let busy = d.busy;
    let open = |id: &'static str, label: &'static str, url: String| {
        let (dlg, view) = (dlg.clone(), view.clone());
        Button::new(id).label(label).disabled(busy).on_click(move |_, window, cx| {
            let Ok(setting) = view.read_with(cx, |v, _| v.browser.clone()) else { return };
            let Some(id) = browser::adspower(&setting).map(str::to_string) else {
                return opened(&dlg, browser::open(&url, &setting), window, cx);
            };
            // AdsPower 可能要先启动环境，放到后台等，期间按钮置灰
            dlg.update(cx, |d, cx| {
                (d.busy, d.error) = (true, None);
                cx.notify();
            });
            let url = url.clone();
            let task = cx.background_spawn(async move { browser::open_adspower(&url, &id) });
            let (dlg, handle) = (dlg.clone(), Window::window_handle(window));
            cx.spawn(async move |cx| {
                let r = task.await;
                let _ = cx.update_window(handle, |_, window, cx| opened(&dlg, r, window, cx));
            })
            .detach();
        })
    };
    let copy = text.clone();
    dialog
        .title(title(t.open_link))
        .w(px(560.))
        .child(
            v_flex()
                .gap_2()
                .child(div().text_sm().line_clamp(6).child(text))
                .when_some(original.clone(), |d, o| d.child(muted(format!("{}{o}", t.original))))
                .when(!l.unwrapped.is_empty(), |d| d.child(muted(format!("{}{}", t.unwrapped, l.unwrapped.join(" → ")))))
                .when(!l.removed.is_empty(), |d| d.child(muted(format!("{}{}", t.removed_params, l.removed.join(t.sep)))))
                .when(url.is_none(), |d| d.child(muted(t.not_web.into())))
                .when_some(d.error.clone(), |d, e| d.child(div().text_xs().text_color(theme.danger).child(format!("{}{e}", t.open_failed)))),
        )
        .footer(
            h_flex()
                .justify_end()
                .gap_2()
                .child(Button::new("cancel").label(t.cancel).on_click(|_, window, cx| window.close_dialog(cx)))
                .child(Button::new("copy").label(t.copy).on_click(move |_, window, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                    window.close_dialog(cx);
                }))
                .when_some(original, |d, o| d.child(open("open-original", t.open_original, o)))
                .when_some(url, |d, u| d.child(open("open", if busy { t.opening } else { t.open }, u).primary())),
        )
}

impl Render for MailPro {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let show = matches!(self.reading, Some(Reading { body: Body::Shown, .. })) && !window.has_active_dialog(cx) && self.menu.is_none();
        let folders = self.show_folders.then(|| self.folders(cx));
        v_flex().size_full().text_size(BODY).child(self.top_bar(cx)).children(self.banner(cx)).child(
            h_flex().flex_1().min_h_0().child(self.rail(cx)).children(folders).child(
                // 列表栏宽度固定（拖分隔条才改），文件夹栏开合、窗口变宽变窄时只改阅读区；窗口窄得放不下时列表栏才让出，最窄 LIST_MIN
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .on_drag_move(cx.listener(|v, e: &DragMoveEvent<Splitter>, _, cx| {
                        let w = (e.event.position.x - e.bounds.left()).clamp(px(LIST_MIN), px(LIST_MAX));
                        if w != v.list_w {
                            v.list_w = w;
                            cx.notify();
                        }
                    }))
                    .child(div().w(self.list_w).min_w(px(LIST_MIN)).h_full().child(self.list(cx)))
                    .child(splitter(cx.theme()))
                    .child(div().flex_1().min_w_0().h_full().child(self.reader(show, cx))),
            ),
        )
    }
}

fn form_dialog(form: &Entity<Form>, view: &WeakEntity<MailPro>, dialog: Dialog, cx: &mut App) -> Dialog {
    let (t, theme) = (t(cx), cx.theme());
    let f = form.read(cx);
    let settings = f.account.is_some();
    let email = f.account.as_ref().map_or_else(|| f.email.read(cx).value(), |a| a.email.clone().into());
    // Gmail、Outlook 的收信、发信服务器都是固定的；Outlook 不用密码，在浏览器里登录
    let (preset, oauth) = (imap::preset(&email).is_some(), imap::oauth_only(&email));
    let password = if preset { t.app_password } else { t.password };
    let direct = f.proxy.read(cx).value().trim().is_empty();
    let field = |label: &'static str, input: &Entity<InputState>| v_flex().gap_1().child(div().text_sm().child(label)).child(Input::new(input));
    let busy = |label| if !f.busy { label } else if oauth { t.waiting_browser } else { t.signing_in };
    let submit = |relogin| {
        let view = view.clone();
        move |_: &ClickEvent, window: &mut Window, cx: &mut App| drop(view.update(cx, |v, cx| v.submit(relogin, window, cx)))
    };
    // 关掉对话框即放弃正在进行的 Outlook 浏览器登录，回环监听随之关闭
    let cancel = {
        let view = view.clone();
        move |cx: &mut App| drop(view.update(cx, |v, _| drop(v.cmd.unbounded_send(Cmd::Cancel))))
    };
    let on_close = cancel.clone();
    dialog
        .title(title(if settings { t.account_settings } else { t.add_account }))
        .w(px(440.))
        .on_close(move |_, _, cx| on_close(cx))
        .child(
            v_flex()
                .gap_3()
                .when(!settings, |d| d.child(field(t.email, &f.email)))
                .when(!settings && oauth, |d| d.child(div().text_sm().text_color(theme.muted_foreground).child(t.outlook_hint)))
                .when(!settings && !oauth, |d| d.child(field(password, &f.secret)))
                .when(!settings && !preset, |d| d.child(h_flex().gap_2().child(field(t.server, &f.host).flex_1()).child(field(t.port, &f.port).w(px(90.)))))
                .when(!preset, |d| d.child(h_flex().gap_2().child(field(t.smtp_server, &f.smtp_host).flex_1()).child(field(t.port, &f.smtp_port).w(px(90.)))))
                .child(field(t.sender_name, &f.name))
                .child(field(t.proxy, &f.proxy))
                .when(direct, |d| d.child(div().text_sm().text_color(theme.warning).child(t.direct_warning)))
                .when_some(f.error.clone(), |d, e| d.child(div().text_xs().text_color(theme.danger).child(e))),
        )
        .footer(
            h_flex()
                .justify_end()
                .gap_2()
                .child(Button::new("cancel").label(t.cancel).on_click(move |_, window, cx| {
                    cancel(cx);
                    window.close_dialog(cx)
                }))
                .when(settings && oauth, |d| d.child(Button::new("relogin").label(busy(t.relogin)).disabled(f.busy).on_click(submit(true))))
                .child(
                    Button::new("ok")
                        .primary()
                        .label(if settings { t.save } else { busy(if oauth { t.sign_in } else { t.add }) })
                        .disabled(f.busy)
                        .on_click(submit(false)),
                ),
        )
}

/// 彻底删除 `place`（账号，文件夹）里的这些邮件前确认
fn delete_dialog(place: (i64, i64), uids: &[u32], view: &WeakEntity<MailPro>, dialog: Dialog, cx: &mut App) -> Dialog {
    let (t, theme) = (t(cx), cx.theme());
    let (view, uids, n) = (view.clone(), uids.to_vec(), uids.len());
    dialog
        .title(title(t.delete_forever))
        .w(px(400.))
        .child(
            v_flex()
                .gap_1()
                .text_sm()
                .child(format!("{}{n}{}", t.picked, t.messages))
                .child(div().text_color(theme.muted_foreground).child(t.delete_forever_hint)),
        )
        .footer(
            h_flex()
                .justify_end()
                .gap_2()
                .child(Button::new("cancel").label(t.cancel).on_click(|_, window, cx| window.close_dialog(cx)))
                .child(Button::new("ok").danger().label(t.delete_forever).on_click(move |_, window, cx| {
                    window.close_dialog(cx);
                    let _ = view.update(cx, |v, cx| v.move_uids(place, uids.clone(), None, window, cx));
                })),
        )
}

/// 选 `place`（账号，文件夹）里这些邮件移动的去处：账号里当前文件夹以外的文件夹
fn move_dialog(folders: &[Folder], place: (i64, i64), uids: &[u32], view: &WeakEntity<MailPro>, dialog: Dialog, cx: &mut App) -> Dialog {
    let (t, theme) = (t(cx), cx.theme());
    let rows = folders.iter().enumerate().map(|(i, f)| {
        let (f, view, uids) = (f.clone(), view.clone(), uids.to_vec());
        h_flex()
            .id(("to", i))
            .gap_2()
            .px_2()
            .py_1p5()
            .rounded(R_MD)
            .cursor_pointer()
            .hover(|d| d.bg(theme.list_hover))
            .child(Icon::new(folder_icon(&f)).small().text_color(theme.muted_foreground))
            .child(div().flex_1().truncate().text_sm().child(folder_label(t, &f)))
            .on_click(move |_, window, cx| {
                window.close_dialog(cx);
                let _ = view.update(cx, |v, cx| v.move_uids(place, uids.clone(), Some(f.clone()), window, cx));
            })
    });
    dialog.title(title(t.move_to.trim_end_matches('…'))).w(px(360.)).child(v_flex().id("folders").max_h(px(420.)).overflow_y_scroll().children(rows))
}

fn hwnd(window: &Window) -> HWND {
    let RawWindowHandle::Win32(h) = HasWindowHandle::window_handle(window).expect("window handle").as_raw() else { unreachable!() };
    HWND(h.hwnd.get() as _)
}

/// 对话框标题：衬线粗体
fn title(s: &str) -> impl IntoElement {
    div().text_base().font_weight(FontWeight::SEMIBOLD).child(s.to_string())
}

/// 专属色：色相按 id 取黄金分割步进，相邻的颜色差得开。账号用账号 id，发件人用 [`name_hash`]
fn hue(id: i64) -> Hsla {
    hsla((id as f32 * 0.618_034).fract(), 0.5, 0.45, 1.)
}

/// 发件人地址的散列，同一个发件人总是同一种颜色
fn name_hash(s: &str) -> i64 {
    s.bytes().fold(0i64, |n, b| n.wrapping_mul(31).wrapping_add(b as i64)) & 0xffff
}

/// 首字母头像：账号是圆角方块，发件人是圆
fn initial(name: &str, color: Hsla, size: f32, radius: Pixels) -> Div {
    div()
        .size(px(size))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(radius)
        .bg(color)
        .text_sm()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(white())
        .child(name.trim_start_matches(['"', '\'', ' ']).chars().next().unwrap_or('?').to_uppercase().to_string())
}

/// 轨道头像右上角的数：有待看新信时红底显示待看数，否则灰底显示收件箱未读数；都为 0 不显示
fn count_badge(fresh: usize, unread: u32, theme: &Theme) -> Option<Div> {
    let (n, bg, fg) = if fresh > 0 { (fresh, theme.danger, theme.danger_foreground) } else { (unread as usize, theme.muted_foreground, theme.background) };
    (n > 0).then(|| {
        div()
            .absolute()
            .top(px(-4.))
            .right(px(-6.))
            .h(px(16.))
            .min_w(px(16.))
            .px(px(4.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(8.))
            .bg(bg)
            .text_color(fg)
            .font_family(MONO)
            .text_size(px(10.))
            .font_weight(FontWeight::SEMIBOLD)
            .child(if n > 99 { "99+".to_string() } else { n.to_string() })
    })
}

/// 待看新信用的红底白字小标：列表行的“新”、横幅开头的标签
fn red_tag(s: impl Into<SharedString>, theme: &Theme) -> Div {
    div().flex_none().px_1().rounded(px(3.)).bg(theme.danger).text_color(theme.danger_foreground).text_xs().font_weight(FontWeight::SEMIBOLD).child(s.into())
}

/// 待看新信数：红底白字的 +N
fn fresh_badge(n: usize, theme: &Theme) -> Div {
    red_tag(format!("+{n}"), theme).font_family(MONO)
}

/// 未读数：灰色等宽数字
fn count(n: u32, theme: &Theme) -> Div {
    div().flex_none().font_family(MONO).text_xs().text_color(theme.muted_foreground).child(n.to_string())
}

/// 发件人：有名字用名字，否则用地址
fn from_text(h: &Header) -> &str {
    if h.from_name.is_empty() { &h.from_addr } else { &h.from_name }
}

fn subject_text(t: &T, h: &Header) -> String {
    if h.subject.is_empty() { t.no_subject.to_string() } else { h.subject.clone() }
}

/// 账号的连接状态：授权失效、断开（原因），连着时为代理地址或直连，加“实时同步”
fn status_text(t: &T, a: &Acct) -> String {
    match &a.error {
        _ if a.expired => t.expired.to_string(),
        Some(e) => format!("{}{e}", t.disconnected),
        None => {
            let route = a.acc.proxy.as_ref().map_or(t.direct.to_string(), |p| format!("{}{p}", t.via_proxy));
            format!("{route} · {}", t.live)
        }
    }
}

/// 附件的小块：回形针、文件名、大小
fn chip(a: &Attachment, theme: &Theme) -> Div {
    h_flex()
        .max_w(px(280.))
        .gap_1()
        .px_2()
        .py_1()
        .rounded(R_MD)
        .border_1()
        .border_color(theme.border)
        .text_xs()
        .child(Icon::new(IconName::Paperclip).xsmall().text_color(theme.muted_foreground))
        .child(div().min_w_0().truncate().child(a.name.clone()))
        .child(div().flex_none().font_family(MONO).text_color(theme.muted_foreground).child(size_text(a.data.len())))
}

/// 文件大小：不到 1 KB 按字节，不到 1 MB 按 KB 进位取整，再大按 MB 留一位小数
fn size_text(n: usize) -> String {
    match n {
        ..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{} KB", n.div_ceil(1024)),
        _ => format!("{:.1} MB", n as f64 / 1_048_576.),
    }
}

/// 按 `role` 取图标，Gmail 标签等自建文件夹用普通文件夹图标
fn folder_icon(f: &Folder) -> IconName {
    match f.role.as_deref() {
        Some("inbox") => IconName::Inbox,
        Some("flagged") => IconName::Star,
        Some("important") => IconName::Tag,
        Some("sent") => IconName::Send,
        Some("drafts") => IconName::FilePen,
        Some("all") => IconName::Mails,
        Some("archive") => IconName::Archive,
        Some("junk") => IconName::OctagonAlert,
        Some("trash") => IconName::Trash,
        _ => IconName::Folder,
    }
}

fn folder_label(t: &T, f: &Folder) -> String {
    match f.role.as_deref().and_then(|r| ROLES.iter().position(|x| *x == r)) {
        Some(i) => t.roles[i].to_string(),
        None => folder_name(&f.name),
    }
}

/// 列表里的时间：今天只显示时刻，今年显示月日，更早带年份
fn short_date(t: &T, date: i64) -> String {
    let d = DateTime::from_timestamp(date, 0).unwrap_or_default().with_timezone(&Local);
    let now = Local::now();
    let f = if d.date_naive() == now.date_naive() {
        "%H:%M"
    } else if d.year() == now.year() {
        t.day
    } else {
        t.full_day
    };
    d.format(f).to_string()
}
