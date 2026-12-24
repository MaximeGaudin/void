use thiserror::Error;

#[derive(Debug, Error)]
pub enum SlackError {
    #[error("API error: {0}")]
    Api(String),

    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("Rate limited after {0} retries: {1}")]
    RateLimited(u32, String),

    #[error(
        "Slack answered with a web page instead of the file: the token cannot read files. \
         Add the user scope files:read to the Slack app, reinstall the app in the workspace, \
         and give the new user token to `void setup` if it changed"
    )]
    NoFileAccess,

    #[error("{0}")]
    Other(String),
}
