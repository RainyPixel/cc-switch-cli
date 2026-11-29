use clap::Subcommand;
use serde::Serialize;
use std::time::{Duration, Instant};

use crate::cli::ui::{create_table, info, success, to_json, warning};
use crate::error::AppError;
use crate::services::{AuthService, ManagedAuthAccount, ManagedAuthDeviceCodeResponse};

const AUTH_PROVIDER_CODEX_OAUTH: &str = "codex_oauth";

#[derive(Subcommand, Debug, Clone)]
pub enum AuthCommand {
    /// Show ChatGPT Codex OAuth authentication status
    Status {
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// List signed-in ChatGPT accounts
    List {
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Sign in to ChatGPT with the Codex OAuth device flow
    Login {
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Set the default ChatGPT account
    Default {
        /// Account id to make default
        account_id: String,
    },
    /// Activate an account for the next standalone Codex process
    Use { account_id: String },
    /// Push managed account tokens into the running Codex daemon without rewriting auth.json
    Push {
        /// Account id to push (defaults to the default account)
        account_id: Option<String>,
    },
    /// Remove a ChatGPT account
    Remove {
        /// Account id to remove
        account_id: String,
        /// Confirm removal without prompting
        #[arg(long)]
        yes: bool,
    },
    /// Remove all ChatGPT Codex OAuth authentication data
    Logout {
        /// Confirm logout without prompting
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LoginCompleted {
    device: ManagedAuthDeviceCodeResponse,
    account: ManagedAuthAccount,
}

pub fn execute(cmd: AuthCommand) -> Result<(), AppError> {
    crate::services::global_proxy::initialize_http_client_from_disk_best_effort();
    let runtime = create_runtime()?;
    match cmd {
        AuthCommand::Status { json } => status(&runtime, json),
        AuthCommand::List { json } => list_accounts(&runtime, json),
        AuthCommand::Login { json } => login(&runtime, json),
        AuthCommand::Default { account_id } => set_default(&runtime, &account_id),
        AuthCommand::Use { account_id } => {
            let account_id = normalize_account_id(&account_id)?;
            let history_remap = runtime
                .block_on(crate::services::codex_account::use_account(account_id))
                .map_err(AppError::Message)?;
            // Best-effort live push into the running daemon; never fails the command.
            report_push_outcome(runtime.block_on(
                crate::services::codex_daemon_bridge::push_account(account_id),
            ));
            if let Some(remap) = history_remap {
                let report = runtime.block_on(remap.run());
                let render = if report.incomplete { warning } else { info };
                println!("{}", render(&report.message));
            }
            Ok(())
        }
        AuthCommand::Push { account_id } => push_account(&runtime, account_id.as_deref()),
        AuthCommand::Remove { account_id, yes } => remove_account(&runtime, &account_id, yes),
        AuthCommand::Logout { yes } => logout(&runtime, yes),
    }
}

const ACTIVATED_RESTART_MESSAGE: &str =
    "Codex account activated. Restart Codex or launch a new Codex process; /new does not reload login.";

fn report_push_outcome(outcome: Result<crate::services::codex_daemon_bridge::PushOutcome, String>) {
    use crate::services::codex_daemon_bridge::PushOutcome;
    match outcome {
        Ok(PushOutcome::Pushed) => println!(
            "{}",
            success(
                "Codex account activated and pushed to the running Codex daemon; the daemon switched live, no restart needed."
            )
        ),
        Ok(PushOutcome::DaemonUnavailable | PushOutcome::TakeoverEnabled) => {
            println!("{}", success(ACTIVATED_RESTART_MESSAGE))
        }
        Ok(PushOutcome::Unsupported(reason)) => {
            println!("{}", success(ACTIVATED_RESTART_MESSAGE));
            println!(
                "{}",
                info(&format!(
                    "Running daemon rejected the live push ({reason}); this daemon build lacks the experimental API, restart Codex to apply the account."
                ))
            );
        }
        Ok(PushOutcome::Failed(reason)) => {
            println!("{}", success(ACTIVATED_RESTART_MESSAGE));
            println!(
                "{}",
                info(&format!(
                    "Live push to the running daemon failed ({reason}); restart Codex to apply the account."
                ))
            );
        }
        Err(reason) => {
            println!("{}", success(ACTIVATED_RESTART_MESSAGE));
            println!(
                "{}",
                info(&format!(
                    "Live push to the running daemon failed ({reason}); restart Codex to apply the account."
                ))
            );
        }
    }
}

fn push_account(
    runtime: &tokio::runtime::Runtime,
    account_id: Option<&str>,
) -> Result<(), AppError> {
    use crate::services::codex_daemon_bridge::PushOutcome;
    let account_id = match account_id {
        Some(account_id) => normalize_account_id(account_id)?.to_string(),
        None => runtime
            .block_on(AuthService::get_status(AUTH_PROVIDER_CODEX_OAUTH))
            .map_err(AppError::Message)?
            .default_account_id
            .ok_or_else(|| {
                AppError::Message(
                    "No default ChatGPT account; pass an account id to push.".to_string(),
                )
            })?,
    };
    let outcome = runtime
        .block_on(crate::services::codex_daemon_bridge::push_account(
            &account_id,
        ))
        .map_err(AppError::Message)?;
    match &outcome {
        PushOutcome::Pushed => println!(
            "{}",
            success(&format!(
                "Pushed account '{account_id}' to the running Codex daemon; it switched live without restart."
            ))
        ),
        PushOutcome::DaemonUnavailable => println!(
            "{}",
            info("No running Codex daemon (control socket not found); nothing was pushed.")
        ),
        PushOutcome::TakeoverEnabled => println!(
            "{}",
            info(
                "Codex proxy takeover is enabled; the daemon authenticates through the cc-switch proxy, so no tokens were pushed."
            )
        ),
        PushOutcome::Unsupported(reason) => println!(
            "{}",
            info(&format!(
                "Daemon rejected the live push ({reason}); this daemon build lacks the experimental API."
            ))
        ),
        PushOutcome::Failed(reason) => {
            return Err(AppError::Message(format!(
                "Push to the running daemon failed: {reason}"
            )))
        }
    }
    if matches!(outcome, PushOutcome::Pushed)
        && crate::services::codex_account::active_account_id().as_deref()
            != Some(account_id.as_str())
    {
        println!(
            "{}",
            info(&format!(
                "Warning: account '{account_id}' differs from the auth.json login; a daemon restart would fall back to the auth.json account. Run `cc-switch auth use {account_id}` to persist the switch."
            ))
        );
    }
    Ok(())
}

fn create_runtime() -> Result<tokio::runtime::Runtime, AppError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| AppError::Message(format!("failed to create async runtime: {error}")))
}

fn status(runtime: &tokio::runtime::Runtime, json: bool) -> Result<(), AppError> {
    let status = runtime
        .block_on(AuthService::get_status(AUTH_PROVIDER_CODEX_OAUTH))
        .map_err(AppError::Message)?;

    if json {
        println!(
            "{}",
            to_json(&status).map_err(|source| AppError::JsonSerialize { source })?
        );
        return Ok(());
    }

    println!("Provider:      ChatGPT (Codex OAuth)");
    println!(
        "Authenticated: {}",
        if status.authenticated { "yes" } else { "no" }
    );
    println!(
        "Default:       {}",
        status.default_account_id.as_deref().unwrap_or("-")
    );
    if let Some(error) = status
        .migration_error
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        println!("Migration:     {error}");
    }
    println!(
        "Codex active:  {}",
        crate::services::codex_account::active_account_id()
            .as_deref()
            .unwrap_or("-")
    );
    println!("Accounts:      {}", status.accounts.len());

    if !status.accounts.is_empty() {
        println!();
        print_accounts(&status.accounts);
    }

    Ok(())
}

fn list_accounts(runtime: &tokio::runtime::Runtime, json: bool) -> Result<(), AppError> {
    let accounts = runtime
        .block_on(AuthService::list_accounts(AUTH_PROVIDER_CODEX_OAUTH))
        .map_err(AppError::Message)?;

    if json {
        println!(
            "{}",
            to_json(&accounts).map_err(|source| AppError::JsonSerialize { source })?
        );
        return Ok(());
    }

    if accounts.is_empty() {
        println!("{}", info("No ChatGPT accounts are signed in."));
        return Ok(());
    }

    print_accounts(&accounts);
    Ok(())
}

fn login(runtime: &tokio::runtime::Runtime, json: bool) -> Result<(), AppError> {
    let device = runtime
        .block_on(AuthService::start_login(AUTH_PROVIDER_CODEX_OAUTH))
        .map_err(AppError::Message)?;

    if json {
        eprintln!(
            "Open {} and enter code {}.",
            device.verification_uri, device.user_code
        );
    } else {
        print_device_instructions(&device);
        println!();
        println!("{}", info("Waiting for authorization..."));
    }

    let account = poll_until_authorized(runtime, &device)?;

    if json {
        let completed = LoginCompleted { device, account };
        println!(
            "{}",
            to_json(&completed).map_err(|source| AppError::JsonSerialize { source })?
        );
    } else {
        println!(
            "{}",
            success(&format!("Signed in as {} ({}).", account.login, account.id))
        );
    }

    Ok(())
}

fn poll_until_authorized(
    runtime: &tokio::runtime::Runtime,
    device: &ManagedAuthDeviceCodeResponse,
) -> Result<ManagedAuthAccount, AppError> {
    let expires_at = Instant::now() + Duration::from_secs(device.expires_in);
    let interval = Duration::from_secs(poll_interval_seconds(device.interval));

    loop {
        match runtime
            .block_on(AuthService::poll_for_account(
                AUTH_PROVIDER_CODEX_OAUTH,
                &device.device_code,
            ))
            .map_err(AppError::Message)?
        {
            Some(account) => return Ok(account),
            None if Instant::now() >= expires_at => {
                return Err(AppError::Message(
                    "Device code expired. Please try again.".to_string(),
                ));
            }
            None => runtime.block_on(sleep_for_next_poll(interval)),
        }
    }
}

async fn sleep_for_next_poll(interval: Duration) {
    tokio::time::sleep(interval).await;
}

fn poll_interval_seconds(server_interval: u64) -> u64 {
    server_interval.max(1)
}

fn set_default(runtime: &tokio::runtime::Runtime, account_id: &str) -> Result<(), AppError> {
    let account_id = normalize_account_id(account_id)?;
    runtime
        .block_on(AuthService::set_default_account(
            AUTH_PROVIDER_CODEX_OAUTH,
            account_id,
        ))
        .map_err(AppError::Message)?;
    println!("{}", success("Default ChatGPT account updated."));
    Ok(())
}

fn remove_account(
    runtime: &tokio::runtime::Runtime,
    account_id: &str,
    yes: bool,
) -> Result<(), AppError> {
    let account_id = normalize_account_id(account_id)?;
    if !yes && !confirm(&format!("Remove ChatGPT account '{account_id}'?"))? {
        println!("{}", info("Cancelled."));
        return Ok(());
    }

    runtime
        .block_on(AuthService::remove_account(
            AUTH_PROVIDER_CODEX_OAUTH,
            account_id,
        ))
        .map_err(AppError::Message)?;
    println!("{}", success("ChatGPT account removed."));
    if crate::services::codex_account::active_account_id().as_deref() == Some(account_id) {
        println!(
            "{}",
            info(
                "This account is still the active Codex login (auth.json). Activate another with `cc-switch auth use <account-id>` or sign out with `codex logout`."
            )
        );
    }
    Ok(())
}

fn logout(runtime: &tokio::runtime::Runtime, yes: bool) -> Result<(), AppError> {
    if !yes && !confirm("Remove all ChatGPT Codex OAuth authentication data?")? {
        println!("{}", info("Cancelled."));
        return Ok(());
    }

    runtime
        .block_on(AuthService::logout(AUTH_PROVIDER_CODEX_OAUTH))
        .map_err(AppError::Message)?;
    println!(
        "{}",
        success("ChatGPT Codex OAuth authentication data removed.")
    );
    Ok(())
}

fn normalize_account_id(account_id: &str) -> Result<&str, AppError> {
    let account_id = account_id.trim();
    if account_id.is_empty() {
        return Err(AppError::InvalidInput(
            "account id cannot be empty".to_string(),
        ));
    }
    Ok(account_id)
}

fn confirm(message: &str) -> Result<bool, AppError> {
    inquire::Confirm::new(message)
        .with_default(false)
        .prompt()
        .map_err(|error| match error {
            inquire::error::InquireError::OperationCanceled
            | inquire::error::InquireError::OperationInterrupted => {
                AppError::Message("__cc_switch_auth_cancelled__".to_string())
            }
            other => AppError::Message(format!("Prompt failed: {other}")),
        })
        .or_else(|error| match error {
            AppError::Message(message) if message == "__cc_switch_auth_cancelled__" => Ok(false),
            other => Err(other),
        })
}

fn print_device_instructions(device: &ManagedAuthDeviceCodeResponse) {
    println!("Open this URL: {}", device.verification_uri);
    println!("Enter code:    {}", device.user_code);
    println!("Expires in:    {} seconds", device.expires_in);
}

fn print_accounts(accounts: &[ManagedAuthAccount]) {
    let mut table = create_table();
    table.set_header(vec!["Default", "Login", "Account ID", "Authenticated At"]);
    for account in accounts {
        table.add_row(vec![
            if account.is_default { "yes" } else { "" }.to_string(),
            account.login.clone(),
            account.id.clone(),
            account.authenticated_at.to_string(),
        ]);
    }
    println!("{table}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_interval_uses_managed_auth_interval_without_extra_backoff() {
        assert_eq!(poll_interval_seconds(0), 1);
        assert_eq!(poll_interval_seconds(5), 5);
        assert_eq!(poll_interval_seconds(8), 8);
        assert_eq!(poll_interval_seconds(10), 10);
    }

    #[test]
    fn poll_sleep_runs_inside_cli_runtime() {
        let runtime = create_runtime().expect("create runtime");
        runtime.block_on(sleep_for_next_poll(Duration::from_millis(1)));
    }

    #[test]
    fn normalize_account_id_rejects_blank_values() {
        assert!(normalize_account_id("  \n").is_err());
        assert_eq!(normalize_account_id(" acc-123 ").unwrap(), "acc-123");
    }
}
