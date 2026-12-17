// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! What a new password must be, and setting a platform administrator's password without the old one
//! or an email: the offline `reset-password` command and `POST /auth/reset-password` from the
//! server itself. Only root and accounts holding `platform.admin` across the platform qualify; any
//! other account resets its password by email.

use domain::iam::PLATFORM_ADMIN_ROLE_KEY;
use kernel::{Error, Result, time::TimestampMicros};
use postgres::repositories::password_resets::{
    AdministratorPasswordReset, PasswordResetRepository,
};

use super::hash_password_off_thread;

pub const MIN_PASSWORD_CHARS: usize = 8;
pub const MAX_PASSWORD_CHARS: usize = 256;

pub fn validate_new_password(password: &str) -> Result<()> {
    let count = password.chars().count();

    if count < MIN_PASSWORD_CHARS {
        return Err(Error::invalid(format!(
            "password must contain at least {MIN_PASSWORD_CHARS} characters"
        )));
    }

    if count > MAX_PASSWORD_CHARS {
        return Err(Error::invalid(format!(
            "password must contain at most {MAX_PASSWORD_CHARS} characters"
        )));
    }

    Ok(())
}

/// Sets the password of root or a platform administrator, and answers the email as the account
/// has it. Every sign-in of the account ends; unlocking it is left to the caller, which knows where
/// the request came from.
pub async fn reset_administrator_password(
    passwords: &dyn PasswordResetRepository,
    email: &str,
    password: &str,
) -> Result<String> {
    let email = email.trim();

    if email.is_empty() {
        return Err(Error::invalid("email is required"));
    }

    validate_new_password(password)?;
    let password_hash = hash_password_off_thread(password).await?;

    let reset = passwords
        .reset_administrator_password(
            email,
            PLATFORM_ADMIN_ROLE_KEY,
            &password_hash,
            TimestampMicros::now(),
        )
        .await?;

    match reset {
        AdministratorPasswordReset::Reset { email } => Ok(email),
        AdministratorPasswordReset::NoAccount => Err(Error::not_found(format!(
            "no active account has the email {email}"
        ))),
        AdministratorPasswordReset::NotAdministrator => Err(Error::forbidden(format!(
            "{email} is neither root nor holds {PLATFORM_ADMIN_ROLE_KEY} across the platform; \
             reset its password by email"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_password_length_is_bounded() {
        assert!(validate_new_password("1234567").is_err());
        assert!(validate_new_password("12345678").is_ok());
        assert!(validate_new_password(&"x".repeat(MAX_PASSWORD_CHARS + 1)).is_err());
    }
}
