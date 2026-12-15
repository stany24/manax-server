use std::time::Duration;

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use manax_library::ErrorCode;

/// A refusal, answered as the status and the number of the error code as the JSON body.
#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: ErrorCode,
    pub retry_after: Option<Duration>,
    /// Asks the client for Basic credentials, for the readers of the OPDS catalog.
    pub challenge: bool,
}

pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    pub fn new(status: StatusCode, code: ErrorCode) -> Self {
        Self {
            status,
            code,
            retry_after: None,
            challenge: false,
        }
    }

    pub fn not_found(code: ErrorCode) -> Self {
        Self::new(StatusCode::NOT_FOUND, code)
    }

    pub fn bad_request(code: ErrorCode) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code)
    }

    pub fn unauthorized(code: ErrorCode) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, code)
    }

    pub fn conflict(code: ErrorCode) -> Self {
        Self::new(StatusCode::CONFLICT, code)
    }

    /// 503 `ServerBusy`: the client may try again.
    pub fn busy() -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, ErrorCode::ServerBusy)
    }

    pub fn forbidden() -> Self {
        Self::new(StatusCode::FORBIDDEN, ErrorCode::TokenDoesNotHavePermission)
    }

    pub fn internal() -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::InternalServerError)
    }

    /// Adds the `WWW-Authenticate` header asking for Basic credentials.
    pub fn challenged(mut self) -> Self {
        self.challenge = true;
        self
    }

    pub fn retry_after(mut self, wait: Duration) -> Self {
        self.retry_after = Some(wait);
        self
    }

    /// Maps a write's error: a unique constraint broken (a name taken, past or without the check) is 409 `code`, any
    /// other error is internal.
    pub fn taken(code: ErrorCode) -> impl Fn(diesel::result::Error) -> Self {
        move |error| match error {
            diesel::result::Error::DatabaseError(diesel::result::DatabaseErrorKind::UniqueViolation, _) => {
                Self::conflict(code)
            }
            error => error.into(),
        }
    }

    /// For the refusals answered without an `ApiError`, by the framework (a body that cannot be read, a method a
    /// route does not take...): the error code of their status. Unprocessable JSON is a 400.
    pub fn for_status(status: StatusCode) -> Self {
        let code = match status {
            StatusCode::UNAUTHORIZED => ErrorCode::TokenRequired,
            StatusCode::FORBIDDEN => ErrorCode::TokenDoesNotHavePermission,
            StatusCode::NOT_FOUND => ErrorCode::EndpointDoesNotExist,
            StatusCode::METHOD_NOT_ALLOWED => ErrorCode::MethodNotAllowed,
            StatusCode::PAYLOAD_TOO_LARGE => ErrorCode::RequestTooLarge,
            StatusCode::UNSUPPORTED_MEDIA_TYPE => ErrorCode::UnsupportedMediaType,
            StatusCode::TOO_MANY_REQUESTS => ErrorCode::TooManyRequests,
            StatusCode::SERVICE_UNAVAILABLE => ErrorCode::ServerBusy,
            status if status.is_server_error() => ErrorCode::InternalServerError,
            _ => ErrorCode::InvalidRequest,
        };
        let status = match status {
            StatusCode::UNPROCESSABLE_ENTITY => StatusCode::BAD_REQUEST,
            status => status,
        };
        Self::new(status, code)
    }
}

/// Marks the responses of an `ApiError`, which the pipeline leaves as they are (see [`crate::pipeline`]).
#[derive(Debug, Clone, Copy)]
pub struct Answered;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut response = (
            self.status,
            [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
            self.code.code().to_string(),
        )
            .into_response();
        response.extensions_mut().insert(Answered);
        if let Some(wait) = self.retry_after {
            let seconds = wait.as_secs() + u64::from(wait.subsec_nanos() > 0);
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        if self.challenge {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Basic realm=\"Manax\", charset=\"UTF-8\""),
            );
        }
        response
    }
}

impl From<diesel::result::Error> for ApiError {
    fn from(error: diesel::result::Error) -> Self {
        tracing::error!(%error, "database error");
        Self::internal()
    }
}

impl From<diesel::r2d2::PoolError> for ApiError {
    fn from(error: diesel::r2d2::PoolError) -> Self {
        tracing::error!(%error, "no database connection");
        Self::busy()
    }
}

impl From<tokio::task::JoinError> for ApiError {
    fn from(error: tokio::task::JoinError) -> Self {
        tracing::error!(%error, "background work failed");
        Self::internal()
    }
}

#[cfg(test)]
mod tests {
    use diesel::result::{DatabaseErrorKind, Error as DieselError};

    use super::*;

    #[test]
    fn a_broken_unique_constraint_is_the_conflict_given() {
        let broken = DieselError::DatabaseError(DatabaseErrorKind::UniqueViolation, Box::new(String::from("UNIQUE")));
        let error = ApiError::taken(ErrorCode::TagAlreadyExists)(broken);
        assert_eq!(
            (error.status, error.code),
            (StatusCode::CONFLICT, ErrorCode::TagAlreadyExists)
        );

        let other = DieselError::DatabaseError(DatabaseErrorKind::ForeignKeyViolation, Box::new(String::from("FK")));
        let error = ApiError::taken(ErrorCode::TagAlreadyExists)(other);
        assert_eq!(
            (error.status, error.code),
            (StatusCode::INTERNAL_SERVER_ERROR, ErrorCode::InternalServerError)
        );
        let error = ApiError::taken(ErrorCode::TagAlreadyExists)(DieselError::NotFound);
        assert_eq!(error.code, ErrorCode::InternalServerError);
    }
}
