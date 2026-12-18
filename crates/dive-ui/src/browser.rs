use gpui::{Action, App, Hsla, NativeView, Window};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BrowserNavState {
    pub url: Option<String>,
    pub title: Option<String>,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub is_loading: bool,
    pub estimated_progress: f64,
}

/// Normalize a user-entered address bar string into a navigable `http(s)://` URL.
pub fn normalize_browser_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Some(trimmed.to_string());
    }
    if trimmed.starts_with("localhost")
        || trimmed.starts_with("127.0.0.1")
        || trimmed.starts_with("[::1]")
    {
        return Some(format!("http://{trimmed}"));
    }
    Some(format!("https://{trimmed}"))
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use anyhow::{Context as _, Result, anyhow};
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel};
    use objc2::{class, msg_send, sel};
    use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, NSURL, NSURLRequest};
    use std::ffi::c_void;
    use std::ptr::NonNull;
    use std::sync::OnceLock;

    #[link(name = "WebKit", kind = "framework")]
    unsafe extern "C" {}

    /// Minimal `WKUIDelegate` so `target="_blank"` links clicked inside the side panel browser
    /// navigate in-place instead of being silently dropped.
    fn ui_delegate_class() -> &'static AnyClass {
        static CLASS: OnceLock<&'static AnyClass> = OnceLock::new();
        CLASS.get_or_init(|| {
            let name = c"DiveSideBrowserUIDelegate";
            if let Some(existing) = AnyClass::get(name) {
                return existing;
            }
            let mut decl = ClassBuilder::new(name, class!(NSObject))
                .expect("failed to declare DiveSideBrowserUIDelegate");
            unsafe extern "C" fn create_web_view(
                _this: *mut AnyObject,
                _sel: Sel,
                web_view: *mut AnyObject,
                _configuration: *mut AnyObject,
                navigation_action: *mut AnyObject,
                _window_features: *mut AnyObject,
            ) -> *mut AnyObject {
                if !web_view.is_null() && !navigation_action.is_null() {
                    unsafe {
                        let request: *mut AnyObject = msg_send![navigation_action, request];
                        if !request.is_null() {
                            let _: *mut AnyObject = msg_send![web_view, loadRequest: request];
                        }
                    }
                }
                std::ptr::null_mut()
            }
            unsafe {
                decl.add_method(
                    sel!(webView:createWebViewWithConfiguration:forNavigationAction:windowFeatures:),
                    create_web_view
                        as unsafe extern "C" fn(
                            *mut AnyObject,
                            Sel,
                            *mut AnyObject,
                            *mut AnyObject,
                            *mut AnyObject,
                            *mut AnyObject,
                        ) -> *mut AnyObject,
                );
            }
            decl.register()
        })
    }

    pub struct SideBrowser {
        webview: Retained<AnyObject>,
        _ui_delegate: Retained<AnyObject>,
        native_view: NativeView,
    }

    impl Drop for SideBrowser {
        fn drop(&mut self) {
            unsafe {
                let nil: *mut AnyObject = std::ptr::null_mut();
                let _: () = msg_send![&*self.webview, setUIDelegate: nil];
                let _: () = msg_send![&*self.webview, stopLoading];
            }
        }
    }

    impl SideBrowser {
        pub fn new(window: &mut Window, cx: &mut App) -> Result<Self> {
            let config_cls = AnyClass::get(c"WKWebViewConfiguration")
                .ok_or_else(|| anyhow!("WebKit WKWebViewConfiguration class unavailable"))?;
            let webview_cls = AnyClass::get(c"WKWebView")
                .ok_or_else(|| anyhow!("WebKit WKWebView class unavailable"))?;

            let webview = unsafe {
                let config_raw: *mut AnyObject = msg_send![config_cls, new];
                let config = Retained::from_raw(config_raw)
                    .ok_or_else(|| anyhow!("failed to allocate WKWebViewConfiguration"))?;
                let alloc: *mut AnyObject = msg_send![webview_cls, alloc];
                let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(480.0, 640.0));
                let raw: *mut AnyObject =
                    msg_send![alloc, initWithFrame: frame, configuration: &*config];
                Retained::from_raw(raw).ok_or_else(|| anyhow!("failed to initialize WKWebView"))?
            };

            let ui_delegate = unsafe {
                let raw: *mut AnyObject = msg_send![ui_delegate_class(), new];
                Retained::from_raw(raw)
                    .ok_or_else(|| anyhow!("failed to allocate DiveSideBrowserUIDelegate"))?
            };

            unsafe {
                let _: () = msg_send![&*webview, setAllowsBackForwardNavigationGestures: Bool::YES];
                let _: () = msg_send![&*webview, setUIDelegate: &*ui_delegate];
            }

            let view_ptr = NonNull::new(Retained::as_ptr(&webview) as *mut c_void)
                .ok_or_else(|| anyhow!("WKWebView pointer was null"))?;
            // SAFETY: `webview` is a live `WKWebView` (an `NSView` subclass) with no superview,
            // created on the main thread inside GPUI's window context.
            let native_view = unsafe { NativeView::new(view_ptr, window, cx) }
                .context("failed to attach WKWebView as GPUI NativeView")?;

            Ok(Self {
                webview,
                _ui_delegate: ui_delegate,
                native_view,
            })
        }

        pub fn native_view(&self) -> NativeView {
            self.native_view.clone()
        }

        pub fn set_background(&self, color: impl Into<Hsla>, cx: &mut App) {
            self.native_view.set_background(color, cx);
        }

        pub fn reserve_action<A: Action>(&self) {
            self.native_view.reserve_action::<A>();
        }

        pub fn navigate(&self, url: &str) -> bool {
            let Some(normalized) = normalize_browser_url(url) else {
                return false;
            };
            let ns_str = NSString::from_str(&normalized);
            let Some(ns_url) = NSURL::URLWithString(&ns_str) else {
                return false;
            };
            let request = NSURLRequest::requestWithURL(&ns_url);
            unsafe {
                let _: *mut AnyObject = msg_send![&*self.webview, loadRequest: &*request];
            }
            true
        }

        pub fn go_back(&self) {
            unsafe {
                let _: *mut AnyObject = msg_send![&*self.webview, goBack];
            }
        }

        pub fn go_forward(&self) {
            unsafe {
                let _: *mut AnyObject = msg_send![&*self.webview, goForward];
            }
        }

        pub fn reload(&self) {
            unsafe {
                let _: *mut AnyObject = msg_send![&*self.webview, reload];
            }
        }

        pub fn stop_loading(&self) {
            unsafe {
                let _: () = msg_send![&*self.webview, stopLoading];
            }
        }

        pub fn nav_state(&self) -> BrowserNavState {
            unsafe {
                let ns_url: Option<Retained<NSURL>> = msg_send![&*self.webview, URL];
                let url = ns_url
                    .and_then(|u| u.absoluteString())
                    .map(|s| s.to_string())
                    .filter(|s| !s.is_empty());
                let ns_title: Option<Retained<NSString>> = msg_send![&*self.webview, title];
                let title = ns_title.map(|s| s.to_string()).filter(|s| !s.is_empty());
                let can_go_back: Bool = msg_send![&*self.webview, canGoBack];
                let can_go_forward: Bool = msg_send![&*self.webview, canGoForward];
                let is_loading: Bool = msg_send![&*self.webview, isLoading];
                let estimated_progress: f64 = msg_send![&*self.webview, estimatedProgress];
                BrowserNavState {
                    url,
                    title,
                    can_go_back: can_go_back.as_bool(),
                    can_go_forward: can_go_forward.as_bool(),
                    is_loading: is_loading.as_bool(),
                    estimated_progress: estimated_progress.clamp(0.0, 1.0),
                }
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::*;
    use anyhow::{Result, anyhow};

    pub struct SideBrowser {
        _private: (),
    }

    impl SideBrowser {
        pub fn new(_window: &mut Window, _cx: &mut App) -> Result<Self> {
            Err(anyhow!(
                "Embedded side panel browser is currently supported on macOS"
            ))
        }

        pub fn native_view(&self) -> NativeView {
            unreachable!()
        }

        pub fn set_background(&self, _color: impl Into<Hsla>, _cx: &mut App) {}

        pub fn reserve_action<A: Action>(&self) {}

        pub fn navigate(&self, _url: &str) -> bool {
            false
        }

        pub fn go_back(&self) {}
        pub fn go_forward(&self) {}
        pub fn reload(&self) {}
        pub fn stop_loading(&self) {}

        pub fn nav_state(&self) -> BrowserNavState {
            BrowserNavState::default()
        }
    }
}

pub use imp::SideBrowser;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_user_entered_urls() {
        assert_eq!(
            normalize_browser_url("https://github.com/CeteFall/dive"),
            Some("https://github.com/CeteFall/dive".into())
        );
        assert_eq!(
            normalize_browser_url("github.com/CeteFall/dive"),
            Some("https://github.com/CeteFall/dive".into())
        );
        assert_eq!(
            normalize_browser_url("localhost:3000/docs"),
            Some("http://localhost:3000/docs".into())
        );
        assert_eq!(normalize_browser_url("   "), None);
    }
}
