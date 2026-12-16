//! Who may join which room, and under what name.

/// What a client asked for when joining.
#[derive(Debug, Clone, Copy)]
pub struct JoinRequest<'a> {
    pub peer: &'a str,
    pub room: &'a str,
    pub name: &'a str,
    pub ticket: Option<&'a str>,
}

/// Who the authorizer says the joining client is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Participant {
    pub name: String,
}

/// Decides whether a join is allowed and under which display name.
pub trait Authorizer: Send + Sync {
    /// `Err` carries a reason that is sent to the client.
    fn authorize(&self, request: &JoinRequest<'_>) -> Result<Participant, String>;
}

/// Lets anyone join any room under the name they chose. Suitable only when
/// access is controlled elsewhere (a private network, an authenticating
/// proxy in front of the WebSocket).
#[derive(Debug, Clone, Copy, Default)]
pub struct AllowAll;

impl Authorizer for AllowAll {
    fn authorize(&self, request: &JoinRequest<'_>) -> Result<Participant, String> {
        Ok(Participant {
            name: request.name.to_owned(),
        })
    }
}
