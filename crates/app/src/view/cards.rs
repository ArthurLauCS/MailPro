//! 右下角的新信卡片：主窗口不在前台时，收件箱新到的待看新信每封一张，叠在任务栏上方的置顶小窗里，出现和点按钮都不抢焦点。
//! 有程序全屏或演示模式时不弹；Windows 11 没有可读的勿扰状态，勿扰不管。
//! 最多同时显示 3 张，新的在上，后来的排队，空出位置就补上；每张停留 30 秒，鼠标悬停时暂停倒数。
//! 卡片窗口只管显示和计时，按钮的操作经通道交给主窗口（[`super::MailPro::on_card`]）。

use super::{fresh_badge, from_text, hue, initial, name_hash, short_date, subject_text};
use crate::i18n::{T, t};
use crate::theme::{BODY, DISPLAY, MONO, R_LG};
use chrono::Local;
use futures::channel::mpsc::UnboundedSender;
use gpui::prelude::*;
use gpui::{
    AnyWindowHandle, App, Bounds, Context, ElementId, Entity, FontWeight, Pixels, Task, Window, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions, div, point, px,
    relative, size, transparent_black,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{ActiveTheme, Root, Sizable, h_flex, v_flex};
use gpui_kit_assets::IconName;
use mailpro_core::store::Header;
use std::time::Duration;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::Shell::{
    DefSubclassProc, QUNS_APP, QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, RemoveWindowSubclass, SHQueryUserNotificationState, SetWindowSubclass,
};
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowRect, MA_NOACTIVATE, SWP_NOACTIVATE, SWP_NOZORDER, SetWindowPos, WM_MOUSEACTIVATE, WM_NCDESTROY};

/// 同时显示几张
const SHOWN: usize = 3;
/// 每张停留几秒
const STAY: u32 = 30;
/// 卡片宽、高，排队提示条高，间距，离屏幕边的距离（逻辑像素）
const W: f32 = 360.;
const H: f32 = 150.;
const BAR: f32 = 40.;
const GAP: f32 = 8.;
const MARGIN: f32 = 12.;

pub struct Card {
    pub account: i64,
    email: String,
    pub h: Header,
    /// 还剩几秒；显示出来才开始倒数
    left: u32,
}

impl Card {
    pub fn new(account: i64, email: String, h: Header) -> Card {
        Card { account, email, h, left: STAY }
    }
}

/// 卡片上的操作，交给主窗口
#[derive(Clone, Copy)]
pub enum Op {
    /// 打开这封：（账号，文件夹，uid）
    Open(i64, i64, u32),
    Read(i64, i64, u32),
    /// 已知晓：（文件夹，uid）
    Ack(i64, u32),
    /// 排队提示条上的“查看全部待看新信”
    All,
}

pub struct Cards {
    /// 先到的在前，前 [`SHOWN`] 张显示出来
    items: Vec<Card>,
    /// 鼠标下的那张（文件夹，uid），它不倒数
    hovered: Option<(i64, u32)>,
    tx: UnboundedSender<Op>,
    /// 卡片窗口，没有卡片时关掉
    window: Option<AnyWindowHandle>,
    /// 打开窗口时主显示器的工作区（去掉任务栏），窗口贴着它的右下角
    area: Bounds<Pixels>,
    /// 窗口当前的高度，卡片数变了才重新摆
    height: f32,
    /// 每秒倒数一次，窗口关掉时停
    tick: Task<()>,
}

impl Cards {
    pub fn new(tx: UnboundedSender<Op>) -> Cards {
        Cards { items: Vec::new(), hovered: None, tx, window: None, area: Bounds::default(), height: 0., tick: Task::ready(()) }
    }

    /// 加卡片，窗口没开就开
    pub fn push(cards: &Entity<Cards>, new: Vec<Card>, cx: &mut App) {
        cards.update(cx, |c, cx| {
            c.items.extend(new);
            cx.notify();
        });
        if cards.read(cx).window.is_some() {
            return;
        }
        let Some(display) = cx.primary_display() else { return };
        // 开窗口时就画第一帧，工作区要先记下；第一帧照样按客户区重摆一次（gpui 开窗口时算的位置差几个像素）
        let area = display.visible_bounds();
        let height = cards.update(cx, |c, _| {
            (c.area, c.height) = (area, 0.);
            height(c.items.len())
        });
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(place(area, height))),
            titlebar: None,
            focus: false,
            kind: WindowKind::PopUp,
            is_movable: false,
            is_resizable: false,
            is_minimizable: false,
            display_id: Some(display.id()),
            // 卡片之间的空隙透出桌面
            window_background: WindowBackgroundAppearance::Transparent,
            ..Default::default()
        };
        let view = cards.clone();
        let Ok(window) = cx.open_window(options, |window, cx| cx.new(|cx| Root::new(view, window, cx).bg(transparent_black()))) else { return };
        let _ = window.update(cx, |_, window, _| unsafe { SetWindowSubclass(super::hwnd(window), Some(no_activate), 1, 0) });
        cards.update(cx, |c, cx| {
            c.window = Some(window.into());
            c.tick = cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    if this.update(cx, |c, cx| c.count_down(cx)).is_err() {
                        break;
                    }
                }
            });
        });
    }

    /// 只留 `keep` 选中的卡片
    pub fn retain(&mut self, keep: impl Fn(&Card) -> bool, cx: &mut Context<Self>) {
        let n = self.items.len();
        self.items.retain(keep);
        if self.items.len() != n {
            cx.notify();
        }
    }

    /// 显示着的、鼠标不在上面的卡片少一秒，到 0 的收起
    fn count_down(&mut self, cx: &mut Context<Self>) {
        let hovered = self.hovered;
        self.items.iter_mut().take(SHOWN).filter(|c| Some((c.h.folder, c.h.uid)) != hovered).for_each(|c| c.left -= 1);
        self.items.retain(|c| c.left > 0);
        cx.notify();
    }

    fn card(&self, c: &Card, t: &'static T, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let (account, folder, uid) = (c.account, c.h.folder, c.h.uid);
        let key = (folder, uid);
        let color = hue(account);
        let send = |op: Op| cx.listener(move |c: &mut Cards, _, _, _| drop(c.tx.unbounded_send(op)));
        let button = |id: &'static str, label: &'static str| Button::new(id).small().label(label);
        v_flex()
            .id(ElementId::Name(format!("card-{folder}-{uid}").into()))
            .relative()
            .h(px(H))
            .flex_none()
            .rounded(R_LG)
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .overflow_hidden()
            .on_hover(cx.listener(move |c, on: &bool, _, cx| {
                c.hovered = if *on { Some(key) } else { c.hovered.filter(|k| *k != key) };
                cx.notify();
            }))
            // 顶上一条账号色，标明哪个邮箱来的信
            .child(div().h(px(3.)).flex_none().bg(color))
            .child(
                h_flex()
                    .h(px(28.))
                    .pl_3()
                    .pr_1()
                    .gap_1p5()
                    .text_xs()
                    .child(div().flex_none().size(px(7.)).rounded(px(2.)).bg(color))
                    .child(div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(c.email.clone()))
                    .child(div().flex_none().ml_auto().text_color(theme.muted_foreground).child(ago(t, c.h.date)))
                    .child(Button::new("close").ghost().xsmall().icon(IconName::X).on_click(cx.listener(move |c, _, _, cx| c.retain(|c| (c.h.folder, c.h.uid) != key, cx)))),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .px_3()
                    .gap_2p5()
                    .items_start()
                    .child(initial(from_text(&c.h), hue(name_hash(&c.h.from_addr)), 32., px(16.)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().truncate().font_family(DISPLAY).font_weight(FontWeight::SEMIBOLD).child(from_text(&c.h).to_string()))
                            .child(div().truncate().font_weight(FontWeight::SEMIBOLD).child(subject_text(t, &c.h)))
                            // 正文开头到边直接裁掉，和列表一样
                            .child(div().text_xs().text_color(theme.muted_foreground).overflow_hidden().whitespace_nowrap().child(c.h.snippet.clone())),
                    ),
            )
            .child(
                h_flex()
                    .h(px(40.))
                    .px_3()
                    .gap_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(button("open", t.view_mail).primary().on_click(send(Op::Open(account, folder, uid))))
                    .child(button("read", t.mark_read).outline().on_click(send(Op::Read(account, folder, uid))))
                    .child(button("ack", t.got_it).outline().on_click(send(Op::Ack(folder, uid))))
                    .child(div().flex_none().ml_auto().font_family(MONO).text_xs().text_color(theme.muted_foreground).child(format!("{}s", c.left))),
            )
            // 底边一条账号色，随剩下的时间缩短
            .child(div().absolute().left_0().bottom_0().h(px(2.)).w(relative(c.left as f32 / STAY as f32)).bg(color))
    }
}

impl Render for Cards {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.items.is_empty() {
            window.remove_window();
            (self.window, self.tick) = (None, Task::ready(()));
            return div();
        }
        // 卡片数变了：窗口改高，底边仍贴着任务栏。gpui 正在画这个窗口，挪窗口放到之后
        let height = height(self.items.len());
        if height != self.height {
            self.height = height;
            let (hwnd, scale, b) = (super::hwnd(window), window.scale_factor(), place(self.area, height));
            let d = move |v: Pixels| (v.as_f32() * scale).round() as i32;
            cx.spawn(async move |_, _| unsafe {
                // gpui 的窗口比画的区域（客户区）多一圈看不见的边：按现在两者的差把目标客户区扩成窗口
                let (mut w, mut c, mut o) = (RECT::default(), RECT::default(), POINT::default());
                let _ = (GetWindowRect(hwnd, &mut w), GetClientRect(hwnd, &mut c), ClientToScreen(hwnd, &mut o));
                let (left, top) = (o.x - w.left, o.y - w.top);
                let (wide, high) = (w.right - w.left - c.right, w.bottom - w.top - c.bottom);
                let _ = SetWindowPos(hwnd, None, d(b.origin.x) - left, d(b.origin.y) - top, d(b.size.width) + wide, d(b.size.height) + high, SWP_NOACTIVATE | SWP_NOZORDER);
            })
            .detach();
        }
        let t = t(cx);
        let queued = &self.items[SHOWN.min(self.items.len())..];
        let shown: Vec<_> = self.items.iter().take(SHOWN).rev().map(|c| self.card(c, t, cx).into_any_element()).collect();
        let bar = (!queued.is_empty()).then(|| {
            let theme = cx.theme();
            // 排队的都是同一个邮箱的就写出邮箱
            let email = queued.iter().all(|c| c.account == queued[0].account).then(|| queued[0].email.clone());
            h_flex()
                .h(px(BAR))
                .flex_none()
                .px_3()
                .gap_2()
                .rounded(R_LG)
                .border_1()
                .border_color(theme.danger.opacity(0.4))
                .bg(theme.background)
                .text_sm()
                .child(fresh_badge(queued.len(), theme))
                .children(email.map(|e| div().min_w_0().truncate().font_weight(FontWeight::SEMIBOLD).child(e)))
                .child(div().flex_none().child(t.more_mail.replace("{n}", &queued.len().to_string())))
                .child(div().flex_1())
                .child(Button::new("all").link().xsmall().label(t.view_fresh).on_click(cx.listener(|c, _, _, _| drop(c.tx.unbounded_send(Op::All)))))
        });
        // 贴着底边排：卡片数变了、窗口还没改高的那一帧，卡片也在原位
        v_flex().size_full().justify_end().gap(px(GAP)).text_size(BODY).text_color(cx.theme().foreground).children(shown).children(bar)
    }
}

/// 点卡片不激活它的窗口，焦点留在用户正在用的程序里（gpui 对点击一律答激活）；窗口销毁时摘掉自己
unsafe extern "system" fn no_activate(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _: usize, _: usize) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_NCDESTROY => drop(unsafe { RemoveWindowSubclass(hwnd, Some(no_activate), 1) }),
        _ => {}
    }
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

/// `n` 张卡片时窗口的高度：最多显示 [`SHOWN`] 张，多出来的再加一条排队提示
fn height(n: usize) -> f32 {
    let shown = n.min(SHOWN) as f32;
    shown * H + (shown - 1.).max(0.) * GAP + if n > SHOWN { GAP + BAR } else { 0. }
}

/// 窗口贴着工作区右下角的位置
fn place(area: Bounds<Pixels>, height: f32) -> Bounds<Pixels> {
    let corner = area.bottom_right();
    Bounds::new(point(corner.x - px(W + MARGIN), corner.y - px(height + MARGIN)), size(px(W), px(height)))
}

/// 收到多久：不到 1 分钟为刚刚，1 小时内按分钟，再早显示时间
fn ago(t: &T, date: i64) -> String {
    match (Local::now().timestamp() - date) / 60 {
        ..1 => t.just_now.into(),
        m @ 1..60 => t.min_ago.replace("{n}", &m.to_string()),
        _ => short_date(t, date),
    }
}

/// 现在不该弹卡片：有程序全屏、演示模式
pub fn quiet() -> bool {
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| [QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN, QUNS_PRESENTATION_MODE, QUNS_APP].contains(&s))
}
