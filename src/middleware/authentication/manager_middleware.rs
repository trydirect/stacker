use crate::helpers::JsonResponse;
use crate::middleware::authentication::*;
use crate::models;
use actix_web::{
    dev::{Service, ServiceRequest, ServiceResponse},
    error::{ErrorBadRequest, ErrorForbidden},
    http::Method,
    Error, HttpMessage,
};
use futures::{
    future::{FutureExt, LocalBoxFuture},
    task::{Context, Poll},
};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

/// Message of the 403 a suspended account gets for a request that changes data.
pub const ACCOUNT_SUSPENDED_MSG: &str = "Account is suspended";

/// A suspended account may read, not change anything: any method other than
/// GET, HEAD and OPTIONS is refused before the handler runs.
pub fn suspended_account_refused(user: Option<&models::User>, method: &Method) -> bool {
    let read = matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    !read && user.map(|user| user.suspended).unwrap_or(false)
}

pub struct ManagerMiddleware<S> {
    pub service: Rc<RefCell<S>>,
}

impl<S, B> Service<ServiceRequest> for ManagerMiddleware<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    S::Future: 'static,
    B: 'static,
{
    type Response = ServiceResponse<B>;
    type Error = S::Error;
    type Future = LocalBoxFuture<'static, Result<ServiceResponse<B>, Error>>;

    fn poll_ready(&self, ctx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        if let Ok(service) = self.service.try_borrow_mut() {
            service.poll_ready(ctx)
        } else {
            Poll::Pending
        }
    }

    fn call(&self, mut req: ServiceRequest) -> Self::Future {
        let service = self.service.clone();
        async move {
            // Metrics endpoints authenticate the scraper in the handler
            // (METRICS_TOKEN); its bearer token is not a user token.
            if crate::helpers::metrics_token::is_metrics_path(req.path()) {
                method::anonym(&mut req)?;
                return Ok(req);
            }

            let _ = method::try_agent(&mut req).await?
                || method::try_jwt(&mut req).await?
                || method::try_oauth(&mut req).await?
                || method::try_query(&mut req).await?
                || method::try_cookie(&mut req).await?
                || method::try_hmac(&mut req).await?
                || method::anonym(&mut req)?;

            Ok(req)
        }
        .then(|req: Result<ServiceRequest, String>| async move {
            match req {
                Ok(req) => {
                    let refused = suspended_account_refused(
                        req.extensions()
                            .get::<Arc<models::User>>()
                            .map(|u| u.as_ref()),
                        req.method(),
                    );
                    if refused {
                        return Err(ErrorForbidden(
                            JsonResponse::<models::Client>::build()
                                .set_msg(ACCOUNT_SUSPENDED_MSG)
                                .to_string(),
                        ));
                    }
                    let fut = service.borrow_mut().call(req);
                    fut.await
                }
                Err(msg) => Err(ErrorBadRequest(
                    JsonResponse::<models::Client>::build()
                        .set_msg(msg)
                        .to_string(),
                )),
            }
        })
        .boxed_local()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(suspended: bool) -> models::User {
        models::User {
            id: "u1".to_string(),
            first_name: "Test".to_string(),
            last_name: "User".to_string(),
            email: "u@example.com".to_string(),
            role: "group_user".to_string(),
            email_confirmed: true,
            mfa_verified: false,
            suspended,
            access_token: None,
        }
    }

    #[test]
    fn a_suspended_account_may_only_read() {
        let suspended = user(true);
        for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
            assert!(
                !suspended_account_refused(Some(&suspended), &method),
                "{method}"
            );
        }
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            assert!(
                suspended_account_refused(Some(&suspended), &method),
                "{method}"
            );
        }
    }

    #[test]
    fn an_active_account_and_a_request_without_user_are_not_refused() {
        let active = user(false);
        for method in [Method::POST, Method::PUT, Method::PATCH, Method::DELETE] {
            assert!(
                !suspended_account_refused(Some(&active), &method),
                "{method}"
            );
            assert!(!suspended_account_refused(None, &method), "{method}");
        }
    }
}
