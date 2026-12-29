//! Why a server cannot be used.

use nexus_language::tr;
use rmcp::{
    service::ClientInitializeError,
    transport::{auth::AuthError, streamable_http_client::StreamableHttpError},
};
use std::{error::Error, fmt, io::ErrorKind};

/// How a server has refused a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// It does not know who asks. Otherwise it does not allow it.
    pub unknown: bool,
    /// What it wants to have.
    pub challenge: Option<String>,
}

/// The texts of the server are not shown or logged, because they can hold secrets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    /// Neither a program nor an address.
    Empty,
    NotFound(String),
    CannotStart(ErrorKind),
    /// The program has ended with this code.
    Ended(Option<i32>),
    BadAddress,
    /// The name of a header that cannot be sent.
    BadHeader(String),
    /// How the connection has failed, for the log.
    Unreachable(String),
    /// It wants another key, or none was given.
    NotAllowed(Refusal),
    /// The user has to sign in, with how the server has asked for it.
    SignIn(Option<String>),
    /// The user is signed in, but it cannot be renewed now.
    NotRenewed,
    /// The code of HTTP.
    Status(u16),
    /// No answer in time.
    Silent,
    /// It answers, but not as it should. With the step, for the log.
    Strange(&'static str),
    /// It was connected before. With the sign of its end, for the log.
    Lost(String),
}

impl Problem {
    /// For the user.
    pub fn text(&self) -> String {
        match self {
            Self::Empty => tr!(
                "没有填程序或地址",
                "There is neither a program nor an address"
            ),
            Self::NotFound(program) => tr!(
                "找不到程序 {program}，可能没有安装",
                "The program {program} was not found. It may not be installed"
            ),
            Self::CannotStart(reason) => {
                tr!(
                    "程序启动不了：{reason}",
                    "The program cannot be started: {reason}"
                )
            }
            Self::Ended(Some(code)) => tr!(
                "程序自己退出了，代码 {code}。请检查参数和密钥",
                "The program ended with the code {code}. Please check the arguments and keys"
            ),
            Self::Ended(None) => tr!("程序自己退出了", "The program ended"),
            Self::BadAddress => tr!(
                "地址不对，要以 http:// 或 https:// 开头",
                "The address is wrong. It must start with http:// or https://"
            ),
            Self::BadHeader(name) => {
                tr!("请求头 {name} 不能用", "The header {name} cannot be used")
            }
            Self::Unreachable(_) => tr!("连不上这个地址", "The address cannot be reached"),
            Self::NotAllowed(_) => tr!(
                "对方不让用，请检查密钥",
                "The server does not allow it. Please check the key"
            ),
            Self::SignIn(_) => tr!("需要登录", "You need to sign in"),
            Self::NotRenewed => tr!(
                "登录暂时没能续上，会自动再试，也可以重新登录。",
                "Couldn’t renew the sign-in for now. Mr Six will try again, or you can sign in again."
            ),
            Self::Status(404) => tr!("这个地址上没有工具", "There are no tools at this address"),
            Self::Status(code) => tr!("对方出错了（{code}）", "The server failed ({code})"),
            Self::Silent => tr!("太久没有回应", "It took too long to answer"),
            Self::Strange(_) => tr!(
                "有回应，但不是能用的 MCP 服务",
                "It answers, but not as an MCP server should"
            ),
            Self::Lost(_) => tr!("连接断了", "The connection was lost"),
        }
    }

    /// Why a connection has not come about.
    pub fn of(error: &ClientInitializeError) -> Self {
        let ClientInitializeError::TransportError { error, .. } = error else {
            return Self::Strange(match error {
                ClientInitializeError::ConnectionClosed(_) => {
                    "the connection ended at the beginning"
                }
                _ => "the beginning",
            });
        };
        Self::of_sending(error.error.as_ref()).unwrap_or(Self::Strange("the way to it"))
    }

    /// Why a request did not get through, if HTTP says so.
    pub fn of_sending(error: &(dyn Error + 'static)) -> Option<Self> {
        let mut next = Some(error);
        while let Some(error) = next {
            if let Some(error) = error.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
                return Some(Self::of_http(error));
            }
            next = error.source();
        }
        None
    }

    /// An answer that only has this code.
    fn of_code(code: u16) -> Self {
        match code {
            401 | 403 => Self::NotAllowed(Refusal {
                unknown: code == 401,
                challenge: None,
            }),
            code => Self::Status(code),
        }
    }

    fn of_http(error: &StreamableHttpError<reqwest::Error>) -> Self {
        use StreamableHttpError as Http;
        match error {
            Http::Client(error) => match error.status() {
                Some(status) => Self::Status(status.as_u16()),
                None if error.is_builder() => Self::BadAddress,
                None => Self::Unreachable(how(error)),
            },
            Http::AuthRequired(_) | Http::InsufficientScope(_) => Self::NotAllowed(Refusal {
                unknown: matches!(error, Http::AuthRequired(_)),
                challenge: error.auth_challenge().map(String::from),
            }),
            Http::Auth(AuthError::AuthorizationRequired) => Self::of_code(401),
            Http::Auth(_) => Self::NotRenewed,
            Http::HttpStatus(error) => Self::of_code(error.status),
            Http::SessionExpired => Self::Status(404),
            Http::ReservedHeaderConflict(name) => Self::BadHeader(name.clone()),
            // Only this text has the code: "HTTP 404 Not Found: " and what the server wrote.
            Http::UnexpectedServerResponse(text) => {
                let code = text.strip_prefix("HTTP ").and_then(|text| text.get(..3));
                match code.and_then(|code| code.parse().ok()) {
                    Some(code) => Self::of_code(code),
                    None => Self::Strange("an answer that is not expected"),
                }
            }
            _ => Self::Strange("the answer of HTTP"),
        }
    }
}

/// How a request has failed, without its address, which can hold a key.
fn how(error: &reqwest::Error) -> String {
    let step = if error.is_timeout() {
        "too slow"
    } else if error.is_connect() {
        "no connection"
    } else {
        "the request broke off"
    };
    let mut next = error.source();
    while let Some(cause) = next {
        if let Some(cause) = cause.downcast_ref::<std::io::Error>() {
            return format!("{step}, {:?}", cause.kind());
        }
        next = cause.source();
    }
    step.into()
}

/// For the log.
impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "neither a program nor an address"),
            Self::NotFound(_) => write!(f, "the program was not found"),
            Self::CannotStart(reason) => write!(f, "the program cannot be started: {reason}"),
            Self::Ended(code) => write!(f, "the program ended with the code {code:?}"),
            Self::BadAddress => write!(f, "the address is wrong"),
            Self::BadHeader(name) => write!(f, "the header {name} cannot be used"),
            Self::Unreachable(how) => write!(f, "the address cannot be reached ({how})"),
            Self::NotAllowed(_) => write!(f, "the server wants another key"),
            Self::SignIn(_) => write!(f, "the user has to sign in"),
            Self::NotRenewed => write!(f, "the sign-in cannot be renewed now"),
            Self::Status(code) => write!(f, "the server answers with HTTP {code}"),
            Self::Silent => write!(f, "no answer in time"),
            Self::Strange(step) => write!(f, "no answer that MCP allows ({step})"),
            Self::Lost(sign) => write!(f, "the connection was lost ({sign})"),
        }
    }
}
