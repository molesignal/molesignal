// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Offline account recovery on the server, for when nobody can sign in: `molesignal reset-mfa` and
//! `molesignal reset-password`. Both connect straight to the metadata database; whoever can run
//! them already holds its credentials.

use std::io::{self, BufRead as _, IsTerminal as _, Write as _};

use kernel::{Error, Result};
use postgres::{MetaStore, repositories::password_resets::PgPasswordResetRepository};
use settings::Settings;

use crate::{
    app::iam::{password::reset_administrator_password, signin_limit},
    infra::signin::PgSigninAttemptRepository,
};

/// 多因素认证离线重置：关掉 `email` 这个账号的多因素认证，它所有设备上的登录作废。返回原来是否
/// 开着；没有这个账号时报错。给 root 丢了验证器、或者所有管理员都进不来时在服务器上用。
pub async fn reset_mfa(settings: &Settings, email: &str) -> Result<bool> {
    let meta = MetaStore::connect(&settings.meta_database).await?;

    crate::infra::mfa::reset_by_email(&meta.pool, email)
        .await?
        .ok_or_else(|| Error::not_found(format!("no account has the email {email}")))
}

/// Sets the password of root or a platform administrator (`platform.admin` across the platform),
/// ends every sign-in of the account and unlocks it. Answers the email as the account has it. Any
/// other account resets its password by email.
pub async fn reset_password(settings: &Settings, email: &str, password: &str) -> Result<String> {
    let meta = MetaStore::connect(&settings.meta_database).await?;
    let passwords = PgPasswordResetRepository::new(meta.pool.clone());
    let email = reset_administrator_password(&passwords, email, password).await?;
    let attempts = PgSigninAttemptRepository::new(meta.pool.clone());

    if let Err(error) = signin_limit::forgive(&attempts, &email, None).await {
        tracing::warn!(error = %error, "reset-password: sign-in failures could not be cleared");
    }

    Ok(email)
}

/// The new password from standard input: asked twice without echo on a terminal, else the first
/// line, so that it never sits in the shell history or the process list.
pub fn read_new_password() -> Result<String> {
    let stdin = io::stdin();

    if !stdin.is_terminal() {
        let mut line = String::new();

        stdin
            .lock()
            .read_line(&mut line)
            .map_err(|error| Error::invalid(format!("read the password from stdin: {error}")))?;

        return Ok(line.trim_end_matches(['\r', '\n']).to_owned());
    }

    let first = prompt_hidden("New password: ")?;
    let second = prompt_hidden("Repeat the new password: ")?;

    if first != second {
        return Err(Error::invalid("the two passwords differ"));
    }

    Ok(first)
}

fn prompt_hidden(prompt: &str) -> Result<String> {
    let io_error = |error: io::Error| Error::internal(format!("read the password: {error}"));

    eprint!("{prompt}");
    io::stderr().flush().map_err(io_error)?;

    let line = {
        let _echo_off = EchoOff::new();
        let mut line = String::new();
        io::stdin().lock().read_line(&mut line).map_err(io_error)?;
        line
    };

    eprintln!();
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// Turns the terminal's echo off for as long as it lives.
struct EchoOff {
    #[cfg(unix)]
    saved: Option<libc::termios>,
}

impl EchoOff {
    #[cfg(unix)]
    fn new() -> Self {
        // SAFETY: `termios` is plain data that `tcgetattr` fills in; both calls only read or
        // write that value and the attributes of standard input.
        let saved = unsafe {
            let mut current = std::mem::zeroed::<libc::termios>();

            if libc::tcgetattr(libc::STDIN_FILENO, &mut current) != 0 {
                None
            } else {
                let mut hidden = current;
                hidden.c_lflag &= !libc::ECHO;
                (libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &hidden) == 0)
                    .then_some(current)
            }
        };

        Self { saved }
    }

    #[cfg(not(unix))]
    fn new() -> Self {
        Self {}
    }
}

impl Drop for EchoOff {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(saved) = self.saved {
            // SAFETY: restores the attributes read in `new`.
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &saved);
            }
        }
    }
}
