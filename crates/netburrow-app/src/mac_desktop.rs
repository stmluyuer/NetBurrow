//! AppKit 由 winit 在主线程驱动。保留它的 NSApplicationDelegate 和输入处理，
//! 用菜单动作唤醒原窗口，不启动第二个事件循环。
use std::{
    cell::RefCell,
    sync::atomic::{AtomicUsize, Ordering},
};

use block2::RcBlock;
use netburrow_core::text;
use objc2::{
    MainThreadMarker, MainThreadOnly, class, define_class, msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, Bool, Sel},
    sel,
};
use objc2_app_kit::{NSAlert, NSApplication, NSMenu, NSMenuItem, NSStatusBar, NSStatusItem};
use objc2_foundation::{
    NSActivityOptions, NSError, NSObject, NSObjectProtocol, NSProcessInfo, NSString,
};

use super::ACTIONS;
use crate::{notifications::Notification, window_state::main_window};

/// 联机时即使窗口最小化也需要准时处理心跳，空闲时不持有活动令牌。
/// 不禁用 Mac 的正常睡眠，也不更改系统电源设置。
pub struct NetworkActivity(Retained<objc2::runtime::ProtocolObject<dyn NSObjectProtocol>>);

impl NetworkActivity {
    pub fn begin() -> Self {
        Self(
            NSProcessInfo::processInfo().beginActivityWithOptions_reason(
                NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
                &NSString::from_str("NetBurrow multiplayer forwarding"),
            ),
        )
    }
}

impl Drop for NetworkActivity {
    fn drop(&mut self) {
        // 令牌只由 begin 创建，且恰好归还一次。
        unsafe { NSProcessInfo::processInfo().endActivity(&self.0) };
    }
}

pub fn show_error(message: &str) {
    let Some(mtm) = MainThreadMarker::new() else {
        eprintln!("{message}");
        return;
    };
    let _app = NSApplication::sharedApplication(mtm);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str("NetBurrow"));
    alert.setInformativeText(&NSString::from_str(message));
    alert.runModal();
}

define_class!(
    #[unsafe(super = NSObject)]
    #[thread_kind = MainThreadOnly]
    #[ivars = ()]
    struct NetBurrowMenuTarget;

    unsafe impl NSObjectProtocol for NetBurrowMenuTarget {}

    impl NetBurrowMenuTarget {
        #[unsafe(method(showNetBurrow:))]
        fn show_window(&self, _sender: &NSMenuItem) {
            let mtm = self.mtm();
            let app = NSApplication::sharedApplication(mtm);
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
            if let Some(window) = main_window(mtm) {
                if window.isMiniaturized() { window.deminiaturize(None); }
                window.makeKeyAndOrderFront(None);
            }
            if let Some(actions) = ACTIONS.get() {
                actions.context.request_repaint();
            }
        }

        #[unsafe(method(stopNetBurrow:))]
        fn stop(&self, _sender: &NSMenuItem) {
            if let Some(actions) = ACTIONS.get() {
                actions.stop_requested.store(true, Ordering::Release);
                actions.context.request_repaint();
            }
        }

        #[unsafe(method(quitNetBurrow:))]
        fn quit(&self, _sender: &NSMenuItem) {
            // 不发 terminate: 或直接 close。前者会跳过清理，后者可能触发“保持联机”。
            if let Some(actions) = ACTIONS.get() {
                actions.quit_requested.store(true, Ordering::Release);
                actions.context.request_repaint();
            }
        }
    }
);

struct Menu {
    target: Retained<NetBurrowMenuTarget>,
    status: Retained<NSStatusItem>,
}

// NSMenuItem.target 是弱引用；菜单和接收方一起由主线程持有到退出。
thread_local! {
    static MENU: RefCell<Option<Menu>> = const { RefCell::new(None) };
}

fn add_item(menu: &NSMenu, target: &NetBurrowMenuTarget, title: &str, action: Sel, key: &str) {
    // 该菜单只注册上方定义的三个单参数动作。
    unsafe {
        let item = menu.addItemWithTitle_action_keyEquivalent(
            &NSString::from_str(title),
            Some(action),
            &NSString::from_str(key),
        );
        item.setTarget(Some(target));
    }
}

pub fn install() -> Result<(), String> {
    let unavailable = text!(
        "无法设置菜单栏，可使用 Dock 恢复窗口",
        "Menu bar unavailable. Restore the window from the Dock."
    );
    let mtm = MainThreadMarker::new().ok_or(unavailable)?;
    let app = NSApplication::sharedApplication(mtm);
    let app_menu = app
        .mainMenu()
        .and_then(|bar| bar.itemAtIndex(0))
        .and_then(|item| item.submenu())
        .ok_or(unavailable)?;
    let target: Retained<NetBurrowMenuTarget> = unsafe {
        let this = NetBurrowMenuTarget::alloc(mtm).set_ivars(());
        msg_send![super(this), init]
    };
    let status = NSStatusBar::systemStatusBar().statusItemWithLength(-1.);
    let button = status.button(mtm).ok_or(unavailable)?;
    button.setTitle(&NSString::from_str("NB"));
    button.setToolTip(Some(&NSString::from_str("NetBurrow")));
    let menu = NSMenu::new(mtm);
    status.setMenu(Some(&menu));

    // 替换 winit 默认的退出动作。保留关于、服务、隐藏，以及 egui-winit
    // 对 Command+C/V/A 的处理；再注册同名“编辑”快捷键反而会吞掉输入事件。
    for item in app_menu.itemArray().iter() {
        if item.action() == Some(sel!(terminate:)) {
            app_menu.removeItem(&item);
        }
    }
    for (menu, main) in [(&*menu, false), (&*app_menu, true)] {
        add_item(
            menu,
            &target,
            text!("显示 NetBurrow", "Show NetBurrow"),
            sel!(showNetBurrow:),
            "",
        );
        add_item(
            menu,
            &target,
            text!("停止联机或转发", "Stop multiplayer or forwarding"),
            sel!(stopNetBurrow:),
            "",
        );
        if main {
            // 让 AppKit 向当前窗口发送标准动作，关闭行为仍取决于用户设置。
            unsafe {
                menu.addItemWithTitle_action_keyEquivalent(
                    &NSString::from_str(text!("最小化", "Minimize")),
                    Some(sel!(performMiniaturize:)),
                    &NSString::from_str("m"),
                );
                menu.addItemWithTitle_action_keyEquivalent(
                    &NSString::from_str(text!("关闭窗口", "Close Window")),
                    Some(sel!(performClose:)),
                    &NSString::from_str("w"),
                );
            }
        }
        menu.addItem(&NSMenuItem::separatorItem(mtm));
        add_item(
            menu,
            &target,
            text!("退出 NetBurrow", "Quit NetBurrow"),
            sel!(quitNetBurrow:),
            if main { "q" } else { "" },
        );
    }
    MENU.with(|value| value.replace(Some(Menu { target, status })));
    Ok(())
}

/// 在主窗口绘制后检查应用自己的 AppKit 对象。不要求窗口抢到焦点、屏幕解锁
/// 或状态栏有空位，也不向其他应用发送事件。
pub fn verify_mac_desktop_and_quit() -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("AppKit check is not on the main thread")?;
    let window = main_window(mtm).ok_or("NetBurrow window missing from NSApplication")?;
    if !window.isVisible() || window.isMiniaturized() {
        return Err("NetBurrow window is not shown".into());
    }
    let size = window.frame().size;
    let scale = window.backingScaleFactor();
    if !scale.is_finite() || scale <= 0. || crate::window_state::capture().is_none() {
        return Err("Cannot read a valid window frame and scale".into());
    }
    let app_menu = NSApplication::sharedApplication(mtm)
        .mainMenu()
        .and_then(|bar| bar.itemAtIndex(0))
        .and_then(|item| item.submenu())
        .ok_or("Application menu not installed")?;
    MENU.with(|cell| -> Result<(), String> {
        let state = cell.borrow();
        let state = state.as_ref().ok_or("Menu target was not retained")?;
        let status = &state.status;
        let button = status.button(mtm).ok_or("Missing status bar button")?;
        if status.statusBar().is_none() || button.title().to_string() != "NB" {
            return Err("NB status item is not attached to the menu bar".into());
        }
        let menu = status.menu(mtm).ok_or("Missing NB menu")?;
        let target: &AnyObject = &state.target;
        for (menu, main) in [(&*menu, false), (&*app_menu, true)] {
            let items = menu.itemArray();
            for action in [sel!(showNetBurrow:), sel!(stopNetBurrow:), sel!(quitNetBurrow:)] {
                let item = items.iter().find(|item| item.action() == Some(action))
                    .ok_or_else(|| format!("Missing menu action {action:?}"))?;
                if !state.target.respondsToSelector(action)
                    || !item.target().is_some_and(|bound| std::ptr::eq(&*bound, target))
                {
                    return Err(format!("Unbound menu action {action:?}"));
                }
                if main && action == sel!(quitNetBurrow:) {
                    // NSMenuItem 以 NSUInteger 返回 NSEventModifierFlags，Command 是第 20 位。
                    let modifiers: usize = unsafe { msg_send![&*item, keyEquivalentModifierMask] };
                    if item.keyEquivalent().to_string() != "q" || modifiers != 1 << 20 {
                        return Err("Command-Q is not bound to NetBurrow quit".into());
                    }
                    // 通过实际菜单项目触发退出，不合成键盘事件或调用系统自动化。
                    menu.performActionForItemAtIndex(menu.indexOfItem(&item));
                    if !ACTIONS.get().is_some_and(|a| a.quit_requested.load(Ordering::Acquire)) {
                        return Err("AppKit quit action was not delivered".into());
                    }
                }
            }
        }
        Ok(())
    })?;
    println!(
        "AppKit window: {:.0}x{:.0} pt, scale {scale:.1}; NB menu, Command-Q bound, quit dispatched",
        size.width, size.height
    );
    Ok(())
}

pub fn shutdown() {
    MENU.with(|value| {
        if let Some(menu) = value.take() {
            NSStatusBar::systemStatusBar().removeStatusItem(&menu.status);
        }
    });
    // 桌面自检和从未提交提醒的会话退出时，不触碰通知中心。
    if NOTICE.load(Ordering::Acquire) != 0 {
        dismiss();
    }
}

#[link(name = "UserNotifications", kind = "framework")]
unsafe extern "C" {}

static NOTICE: AtomicUsize = AtomicUsize::new(0);
static NOTICE_SUBMIT: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn center() -> Option<Retained<AnyObject>> {
    // 未打包的调试进程没有 bundle id，调用 currentNotificationCenter 会抛出异常。
    unsafe {
        let bundle: Retained<AnyObject> = msg_send![class!(NSBundle), mainBundle];
        let id: Option<Retained<NSString>> = msg_send![&*bundle, bundleIdentifier];
        id?;
        let class = AnyClass::get(c"UNUserNotificationCenter")?;
        msg_send![class, currentNotificationCenter]
    }
}

fn dismiss() {
    let _submit = NOTICE_SUBMIT.lock().unwrap_or_else(|e| e.into_inner());
    if NOTICE.load(Ordering::Acquire) == 0 { return; }
    NOTICE.fetch_add(1, Ordering::AcqRel);
    if let Some(center) = center() {
        unsafe {
            let _: () = msg_send![&*center, removeAllPendingNotificationRequests];
            let _: () = msg_send![&*center, removeAllDeliveredNotifications];
        }
    }
}

pub fn notify(notification: &Notification) -> bool {
    if notification.title.is_empty() {
        dismiss();
        return true;
    }
    let Some(center) = center() else { return false };
    let (title, body, warning) = (notification.title, notification.body, notification.warning);
    let number = {
        let _submit = NOTICE_SUBMIT.lock().unwrap_or_else(|e| e.into_inner());
        NOTICE.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
    };

    // 只有第一次发生有意义的联机事件才询问系统授权。等待授权时若状态变化，
    // 不再补发旧提醒；回调只捕获静态文本，不持有 UI、组码或连接对象。
    let authorized = RcBlock::new(move |allowed: Bool, error: *mut NSError| {
        if !allowed.as_bool() || !error.is_null() {
            netburrow_core::diagnostics::record(
                "WARN",
                "notification",
                "macOS notification permission unavailable",
            );
            return;
        }
        if NOTICE.load(Ordering::Acquire) != number {
            return;
        }
        let Some(center) = self::center() else { return };
        let completed = RcBlock::new(|error: *mut NSError| {
            if !error.is_null() {
                netburrow_core::diagnostics::record(
                    "WARN",
                    "notification",
                    "macOS rejected notification",
                );
            }
        });
        unsafe {
            let content: Retained<AnyObject> = msg_send![class!(UNMutableNotificationContent), new];
            let title = if warning {
                format!("⚠ {title}")
            } else {
                title.into()
            };
            let _: () = msg_send![&*content, setTitle: &*NSString::from_str(&title)];
            let _: () = msg_send![&*content, setBody: &*NSString::from_str(body)];
            let request: Retained<AnyObject> = msg_send![class!(UNNotificationRequest),
                requestWithIdentifier: &*NSString::from_str("netburrow.connection"),
                content: &*content,
                trigger: Option::<&AnyObject>::None
            ];
            // 授权回调在后台线程；提交与清除串行，防止退出后迟到旧提醒。
            let _submit = NOTICE_SUBMIT.lock().unwrap_or_else(|e| e.into_inner());
            if NOTICE.load(Ordering::Acquire) != number { return; }
            let _: () = msg_send![&*center, addNotificationRequest: &*request, withCompletionHandler: &*completed];
        }
    });
    unsafe {
        // UNAuthorizationOptionAlert，仅静默横幅；提交异步请求不表示系统已经展示。
        let _: () = msg_send![&*center, requestAuthorizationWithOptions: 1usize << 2, completionHandler: &*authorized];
    }
    true
}
