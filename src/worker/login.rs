use super::*;
use crate::login::{Attempt, Operation};
impl Worker {
    pub(super) fn cancel_login(&mut self) -> Result<()> {
        let account = self.view.account.as_ref().context("No account selected")?;
        let attempt = self
            .view
            .local
            .login
            .as_ref()
            .context("No sign-in in progress")?;
        anyhow::ensure!(
            account.id == attempt.account,
            "Login belongs to a different account"
        );
        let id = attempt
            .operation
            .as_deref()
            .context("Resume the sign-in request before cancelling")?;
        self.backend()?.cancel_login(&account.id, id)?;
        self.poll_login()
    }
    pub(super) fn create_profile(&mut self) -> Result<()> {
        anyhow::ensure!(self.view.needs_profile, "A profile is already configured");
        let id = self
            .settings
            .account
            .as_ref()
            .or(self.view.local.account.as_ref())
            .cloned()
            .unwrap_or_else(|| format!("account-{}", uuid::Uuid::new_v4()));
        self.view.local.account = Some(id.clone());
        self.save()?;
        self.backend()?.create_account(&id)?;
        self.poll()
    }
    pub(super) fn begin_login(&mut self, qr: bool) -> Result<()> {
        let account = self.view.account.clone().context("No account configured")?;
        if account.authenticated {
            return Ok(());
        }
        if self
            .view
            .login
            .operation
            .as_ref()
            .is_some_and(|op| !op.terminal())
        {
            return Ok(());
        }
        if self.view.local.login.is_none() {
            self.view.local.login = Some(Attempt {
                account: account.id.clone(),
                key: uuid::Uuid::new_v4().to_string(),
                qr,
                operation: None,
            });
        }
        // A lost admission response is retried only by an explicit action,
        // using exactly the original options and idempotency key.
        self.save()?;
        let attempt = self
            .view
            .local
            .login
            .as_ref()
            .context("Missing login attempt")?;
        anyhow::ensure!(
            attempt.account == account.id,
            "Login belongs to a different account"
        );
        if attempt.operation.is_some() {
            return self.poll_login();
        }
        let operation: Operation = self
            .backend()?
            .login(&account.id, attempt.qr, &attempt.key)?;
        anyhow::ensure!(
            operation.account_id == account.id && operation.kind == "login",
            "Invalid login operation identity"
        );
        self.view
            .local
            .login
            .as_mut()
            .context("Missing login attempt")?
            .operation = Some(operation.id.clone());
        self.view.login = crate::login::Login::default();
        self.view.login.operation = Some(operation);
        self.save()?;
        self.poll_login()
    }
    pub(super) fn poll_login(&mut self) -> Result<()> {
        let Some(attempt) = self.view.local.login.as_ref() else {
            return Ok(());
        };
        let Some(id) = attempt.operation.clone() else {
            return Ok(());
        };
        let account = self.view.account.as_ref().context("No account selected")?;
        anyhow::ensure!(
            attempt.account == account.id,
            "Login belongs to a different account"
        );
        let Some(operation): Option<Operation> = self.backend()?.operation(&account.id, &id)?
        else {
            self.view.local.login = None;
            self.view.login = crate::login::Login::default();
            return self.save();
        };
        anyhow::ensure!(
            operation.id == id && operation.account_id == account.id && operation.kind == "login",
            "Invalid login operation identity"
        );
        if operation.terminal() {
            self.view.login.qr = None;
            self.view.local.login = None;
            self.view.login.operation = Some(operation);
            self.save()?;
            return Ok(());
        }
        let generation = operation.result["qrGeneration"].as_u64();
        let needs_qr = operation.state == "awaiting_scan"
            && operation.result["qrAvailable"].as_bool() == Some(true);
        self.view.login.operation = Some(operation);
        if needs_qr && (self.view.login.qr.is_none() || self.view.login.generation != generation) {
            let bytes = self.backend()?.qr(&account.id, &id, generation)?;
            self.view.login.qr = Some(Arc::new(crate::stickers::decode_qr(&bytes)?));
            self.view.login.generation = generation;
        } else if !needs_qr {
            self.view.login.qr = None;
        }
        Ok(())
    }
}
