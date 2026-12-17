use super::*;
use crate::login::{Attempt, Operation};
impl Worker {
    pub(super) fn logout(&mut self, account: &str) -> Result<()> {
        if !self
            .view
            .account
            .as_ref()
            .is_some_and(|a| a.id == account && a.authenticated)
        {
            return Ok(());
        }
        // Persist the opt-out before admission, even if the response gets lost.
        self.view.local.signed_out = true;
        self.view.local.own_username = None;
        self.view.local.login = None;
        self.save()?;
        let receipt = self.backend()?.logout(account)?;
        if receipt.account_id != account || receipt.kind != "logout" {
            return Err(Error::LoginIdentity);
        }
        // The hub commits local logout before it attempts remote logout.
        if let Some(account) = &mut self.view.account {
            account.authenticated = false;
            account.connection = "disconnected".into();
        }
        self.view.login = Default::default();
        self.automatic_login_started = true;
        self.cancel_reads();
        self.invalidate_history();
        self.view.error = None;
        self.view.logout_operation = Some(receipt.id);
        Ok(())
    }

    pub(super) fn confirm_remote_logout(&mut self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(15);
        while self.view.logout_operation.is_some() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(100));
            if self.poll_logout().is_err() {
                break;
            }
        }
        !self.view.logout_unconfirmed && self.view.logout_operation.is_none()
    }

    pub(super) fn poll_logout(&mut self) -> Result<()> {
        let Some(id) = self.view.logout_operation.as_deref() else {
            return Ok(());
        };
        let account = self.view.account.as_ref().ok_or(Error::NoAccount)?;
        let operation: Option<Operation> = self.backend()?.operation(&account.id, id)?;
        if let Some(op) = &operation {
            if op.id != id || op.account_id != account.id || op.kind != "logout" {
                return Err(Error::LoginIdentity);
            }
            if !op.terminal() && op.state != "needs_review" {
                return Ok(());
            }
        }
        self.view.logout_operation = None;
        self.view.logout_unconfirmed =
            operation.is_none_or(|op| op.result["remoteOutcome"] != "confirmed");
        Ok(())
    }

    pub(super) fn sign_in_automatically(&mut self) -> Result<()> {
        if self.view.local.signed_out {
            self.automatic_login_started = true;
            return Ok(());
        }
        if self.automatic_login_started {
            return Ok(());
        }
        if self
            .view
            .account
            .as_ref()
            .is_some_and(|account| account.connection == "reconnecting")
        {
            return Ok(());
        }
        log::debug!("Starting automatic sign-in");
        self.automatic_login_started = true;
        // Resume admitted operations by polling. An uncertain admission retains its
        // original key and options; replay it once at startup, never on every poll.
        if self
            .view
            .local
            .login
            .as_ref()
            .is_some_and(|a| a.operation.is_some())
            || self.view.login.operation.is_some()
        {
            return Ok(());
        }
        match self.begin_login(false) {
            Err(error) if crate::backend::has_code(&error, "operation_in_progress") => {
                // Admission was rejected, so retry the same journaled request after
                // the backend's account operation finishes. No login was admitted.
                log::debug!("Automatic sign-in waiting for backend account operation");
                self.automatic_login_started = false;
                Ok(())
            }
            result => result,
        }
    }

    pub(super) fn cancel_login(&mut self) -> Result<()> {
        log::debug!("Cancelling sign-in");
        let account = self.view.account.as_ref().ok_or(Error::NoAccount)?;
        let attempt = self.view.local.login.as_ref().ok_or(Error::NoLogin)?;
        if account.id != attempt.account {
            return Err(Error::LoginAccountMismatch);
        }
        let id = attempt
            .operation
            .as_deref()
            .ok_or(Error::LoginNotAdmitted)?;
        self.backend()?.cancel_login(&account.id, id)?;
        self.poll_login()
    }
    pub(super) fn create_profile(&mut self) -> Result<()> {
        if !self.view.needs_profile {
            return Err(Error::ProfileExists);
        }
        let id = self
            .view
            .local
            .account
            .as_ref()
            .cloned()
            .unwrap_or_else(|| format!("account-{}", uuid::Uuid::new_v4()));
        self.view.local.account = Some(id.clone());
        self.save()?;
        self.backend()?.create_account(&id)?;
        self.poll()
    }
    pub(super) fn begin_login(&mut self, qr: bool) -> Result<()> {
        log::debug!("Sign-in requested (qr={qr})");
        let account = self.view.account.clone().ok_or(Error::NoAccount)?;
        if account.authenticated || self.view.logout_operation.is_some() {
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
        self.view.local.signed_out = false;
        self.view.logout_unconfirmed = false;
        if self.view.local.login.is_none() {
            self.view.local.login = Some(Attempt {
                account: account.id.clone(),
                key: uuid::Uuid::new_v4().to_string(),
                qr,
                operation: None,
            });
        }
        // Replaying a lost admission response must use the original options and key.
        self.save()?;
        let attempt = self.view.local.login.as_ref().ok_or(Error::NoLogin)?;
        if attempt.account != account.id {
            return Err(Error::LoginAccountMismatch);
        }
        if attempt.operation.is_some() {
            return self.poll_login();
        }
        let operation: Operation = self
            .backend()?
            .login(&account.id, attempt.qr, &attempt.key)?;
        if operation.account_id != account.id || operation.kind != "login" {
            return Err(Error::LoginIdentity);
        }
        self.view
            .local
            .login
            .as_mut()
            .ok_or(Error::NoLogin)?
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
        let account = self.view.account.as_ref().ok_or(Error::NoAccount)?;
        if attempt.account != account.id {
            return Err(Error::LoginAccountMismatch);
        }
        let Some(id) = attempt.operation.clone() else {
            if account.authenticated {
                // An admission with a lost response no longer needs replay once
                // this account is authenticated. Do not retain it as pending.
                log::debug!("Clearing unadmitted sign-in journal for authenticated account");
                self.view.local.login = None;
                self.view.login = crate::login::Login::default();
                self.save()?;
            }
            return Ok(());
        };
        let Some(operation): Option<Operation> = self.backend()?.operation(&account.id, &id)?
        else {
            self.view.local.login = None;
            self.view.login = crate::login::Login::default();
            return self.save();
        };
        if operation.id != id || operation.account_id != account.id || operation.kind != "login" {
            return Err(Error::LoginIdentity);
        }
        if self
            .view
            .login
            .operation
            .as_ref()
            .map(|previous| &previous.state)
            != Some(&operation.state)
        {
            log::debug!("Sign-in state changed: {}", operation.state);
        }
        if operation.terminal() {
            self.view.login.clear_qr();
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
            log::debug!("Fetching new sign-in QR generation");
            // Never leave an older challenge visible if fetching its replacement fails.
            self.view.login.clear_qr();
            let bytes = self.backend()?.qr(&account.id, &id, generation)?;
            self.view.login.qr = Some(Arc::new(
                crate::stickers::decode_qr(&bytes).map_err(Error::Media)?,
            ));
            self.view.login.qr_matrix = match crate::qr::prepare_png(&bytes) {
                Ok(qr) => Some(Arc::new(qr)),
                Err(error) => {
                    eprintln!("Using original QR image: {error}");
                    None
                }
            };
            self.view.login.generation = generation;
        } else if !needs_qr {
            self.view.login.clear_qr();
        }
        Ok(())
    }
}
