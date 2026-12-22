//! CEF C-API adapter for the URL policy kept in this module.

use cef::*;

use super::{CefRequestHandler as RequestPolicy, CspResponseInterceptor};

pub fn cef_request_handler(policy: RequestPolicy) -> RequestHandler {
    PolicyRequestHandler::new(policy)
}

/// Allow only the bundle origin's loopback-network prompt. All other permission prompts are denied.
pub fn cef_permission_handler() -> PermissionHandler {
    BundleLoopbackPermissionHandler::new()
}

fn should_grant_loopback_permission(origin: &str, requested_permissions: u32) -> bool {
    origin == super::BUNDLE_ORIGIN
        && requested_permissions == PermissionRequestTypes::LOOPBACK_NETWORK.get_raw()
}

/// Attach the bundle CSP while a CEF resource handler is constructing response headers.
/// `OnResourceResponse` is read-only in CEF 156 and must not be used for this mutation.
pub fn apply_csp_response_header(
    response: &mut Response,
    interceptor: &CspResponseInterceptor,
    url: &str,
) -> bool {
    if response.is_read_only() != 0 {
        return false;
    }
    let Some((header_name, header_value)) = interceptor.intercept(url) else {
        return false;
    };
    replace_response_header(response, header_name, header_value);
    true
}

wrap_permission_handler! {
    struct BundleLoopbackPermissionHandler;

    impl PermissionHandler {
        fn on_show_permission_prompt(
            &self,
            _browser: Option<&mut Browser>,
            _prompt_id: u64,
            requesting_origin: Option<&CefString>,
            requested_permissions: u32,
            callback: Option<&mut PermissionPromptCallback>,
        ) -> i32 {
            let origin = requesting_origin.map(CefString::to_string).unwrap_or_default();
            let grant = should_grant_loopback_permission(&origin, requested_permissions);
            let result = if grant {
                PermissionRequestResult::ACCEPT
            } else {
                PermissionRequestResult::DENY
            };
            let Some(callback) = callback else {
                return 0;
            };
            callback.cont(result);
            1
        }
    }
}

wrap_request_handler! {
    struct PolicyRequestHandler {
        policy: RequestPolicy,
    }

    impl RequestHandler {
        fn resource_request_handler(
            &self,
            _browser: Option<&mut cef::Browser>,
            _frame: Option<&mut cef::Frame>,
            _request: Option<&mut Request>,
            _is_navigation: i32,
            _is_download: i32,
            _request_initiator: Option<&cef::CefString>,
            _disable_default_handling: Option<&mut i32>,
        ) -> Option<ResourceRequestHandler> {
            Some(PolicyResourceRequestHandler::new(self.policy.clone()))
        }
    }
}

wrap_resource_request_handler! {
    struct PolicyResourceRequestHandler {
        policy: RequestPolicy,
    }

    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut cef::Browser>,
            _frame: Option<&mut cef::Frame>,
            request: Option<&mut Request>,
            _callback: Option<&mut cef::Callback>,
        ) -> ReturnValue {
            let Some(request) = request else {
                return ReturnValue::CANCEL;
            };
            let userfree_url = request.url();
            let url = CefString::from(&userfree_url).to_string();
            match self.policy.on_before_resource_load(&url) {
                super::RequestDecision::AllowBundled => ReturnValue::CONTINUE,
                super::RequestDecision::AllowLoopback { authorization } => {
                    let method = CefString::from(&request.method()).to_string();
                    if !method.eq_ignore_ascii_case("OPTIONS") {
                        replace_request_authorization(request, &authorization);
                    }
                    ReturnValue::CONTINUE
                }
                super::RequestDecision::Cancel => {
                    let scheme = url.split_once(':').map_or("other", |(scheme, _)| {
                        if scheme.eq_ignore_ascii_case("http") {
                            "http"
                        } else if scheme.eq_ignore_ascii_case("https") {
                            "https"
                        } else if scheme.eq_ignore_ascii_case("ws") {
                            "ws"
                        } else if scheme.eq_ignore_ascii_case("wss") {
                            "wss"
                        } else {
                            "other"
                        }
                    });
                    let header_name = CefString::from("Upgrade");
                    let upgrade = request.header_by_name(Some(&header_name));
                    let websocket_upgrade = is_websocket_upgrade(&CefString::from(&upgrade).to_string());
                    let resource_type = format!("{:?}", request.resource_type());
                    log::warn!(
                        "CEF blocked a non-allowlisted resource request: scheme={scheme} type={resource_type} websocket_upgrade={websocket_upgrade}"
                    );
                    ReturnValue::CANCEL
                }
            }
        }
    }
}

fn is_websocket_upgrade(value: &str) -> bool {
    value.eq_ignore_ascii_case("websocket")
}

#[cfg(test)]
mod permission_tests {
    use super::*;

    #[test]
    fn identifies_websocket_upgrade_headers_case_insensitively() {
        assert!(is_websocket_upgrade("websocket"));
        assert!(is_websocket_upgrade("WebSocket"));
        assert!(!is_websocket_upgrade("keep-alive"));
        assert!(!is_websocket_upgrade(""));
    }

    #[test]
    fn grants_only_the_bundle_origin_loopback_permission() {
        let loopback = PermissionRequestTypes::LOOPBACK_NETWORK.get_raw();
        assert!(should_grant_loopback_permission(
            "omo-app://bundle/",
            loopback
        ));
        assert!(!should_grant_loopback_permission(
            "omo-app://bundle",
            loopback
        ));
        assert!(!should_grant_loopback_permission(
            "omo-app://bundle/extra",
            loopback
        ));
        assert!(!should_grant_loopback_permission(
            "https://example.test",
            loopback
        ));
        assert!(!should_grant_loopback_permission(
            "omo-app://bundle",
            PermissionRequestTypes::LOCAL_NETWORK.get_raw()
        ));
        assert!(!should_grant_loopback_permission(
            "omo-app://bundle",
            loopback | PermissionRequestTypes::LOCAL_NETWORK.get_raw()
        ));
    }
}

fn replace_request_authorization(request: &mut Request, authorization: &str) {
    let mut existing = CefStringMultimap::new();
    request.header_map(Some(&mut existing));
    let mut headers = CefStringMultimap::new();
    for (name, values) in existing {
        if !name.eq_ignore_ascii_case("authorization") {
            for value in values {
                headers.append(&name, &value);
            }
        }
    }
    headers.append("Authorization", authorization);
    request.set_header_map(Some(&mut headers));
}

fn replace_response_header(response: &mut Response, name: &str, value: &str) {
    let mut existing = CefStringMultimap::new();
    response.header_map(Some(&mut existing));
    let mut headers = CefStringMultimap::new();
    for (header_name, values) in existing {
        if !header_name.eq_ignore_ascii_case(name) {
            for header_value in values {
                headers.append(&header_name, &header_value);
            }
        }
    }
    headers.append(name, value);
    response.set_header_map(Some(&mut headers));
}
