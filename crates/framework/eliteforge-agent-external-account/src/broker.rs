use async_trait::async_trait;
use eliteforge_agent_core::RunContext;

use crate::{
    ExternalAccountError, ExternalAccountSummary, ExternalCredentialLease,
    ExternalCredentialRequest,
};

/// Host-owned registry of connected external accounts and credential minting.
///
/// The Framework Host API resolves the broker with
/// `run.extensions.get::<Arc<dyn ExternalAccountBroker>>()`; hosts insert it
/// into `RunRequest.extensions` for every run that may use external accounts.
/// The broker receives only requests the package manifest already allows and
/// must still authorize the calling run against its own account ownership.
#[async_trait]
pub trait ExternalAccountBroker: Send + Sync {
    /// Connected accounts of one kind visible to this run; empty when none.
    async fn list_accounts(
        &self,
        run: &RunContext,
        account_kind: &str,
    ) -> Result<Vec<ExternalAccountSummary>, ExternalAccountError>;
    /// Issues a short-lived access token after verifying the connected account
    /// actually granted `request.scopes`.
    async fn acquire_credential(
        &self,
        run: &RunContext,
        request: &ExternalCredentialRequest,
    ) -> Result<ExternalCredentialLease, ExternalAccountError>;
}
