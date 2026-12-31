// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use base64::Engine as _;
use domain::synthetics::{ProbeAgentToken, ProbeAgentTokenInstructions, ProbeAgentTokenStatus};
use kernel::{Error, Result, ids::Id, time::TimestampMicros};
use postgres::repositories::api_tokens::{generate_token, shown_prefix};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use super::{SyntheticService, model::validate_name};

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateAgentTokenInput {
    pub name: String,
    pub location_id: Id,
    /// Microseconds; 0 for a token that never expires.
    #[serde(default = "default_expires_in")]
    pub expires_in: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RotateAgentTokenInput {
    /// Microseconds; 0 for a token that never expires.
    #[serde(default = "default_expires_in")]
    pub expires_in: i64,
}

const DAY: i64 = 24 * 60 * 60 * 1_000_000;

/// Ninety days.
const fn default_expires_in() -> i64 {
    90 * DAY
}

impl SyntheticService {
    pub async fn create_agent_token(
        &self,
        org_id: &Id,
        actor_id: &Id,
        input: CreateAgentTokenInput,
    ) -> Result<ProbeAgentTokenInstructions> {
        self.ensure_probe_registration_configured()?;
        validate_name(&input.name, 128, "Agent Token name")?;
        validate_expires_in(input.expires_in)?;
        let now = TimestampMicros::now();
        let plaintext = generate_token();

        let token = self
            .repository
            .create_agent_token(
                ProbeAgentToken {
                    id: Id::new(),
                    organization_id: org_id.clone(),
                    location_id: input.location_id,
                    name: input.name.trim().to_string(),
                    token_prefix: shown_prefix(&plaintext).to_string(),
                    status: ProbeAgentTokenStatus::Active,
                    expires_at: expires_at(now, input.expires_in),
                    last_used_at: None,
                    created_by: actor_id.clone(),
                    created_at: now,
                    rotated_at: None,
                    disabled_at: None,
                    updated_at: now,
                },
                Sha256::digest(plaintext.as_bytes()).to_vec(),
            )
            .await?;

        Ok(self.agent_token_instructions(token, plaintext))
    }

    pub async fn list_agent_tokens(&self, org_id: &Id) -> Result<Vec<ProbeAgentToken>> {
        self.repository.list_agent_tokens(org_id).await
    }

    pub async fn rotate_agent_token(
        &self,
        org_id: &Id,
        token_id: &Id,
        input: RotateAgentTokenInput,
    ) -> Result<ProbeAgentTokenInstructions> {
        self.ensure_probe_registration_configured()?;
        validate_expires_in(input.expires_in)?;
        let now = TimestampMicros::now();
        let plaintext = generate_token();

        let token = self
            .repository
            .rotate_agent_token(
                org_id,
                token_id,
                Sha256::digest(plaintext.as_bytes()).to_vec(),
                shown_prefix(&plaintext),
                expires_at(now, input.expires_in),
                now,
            )
            .await?;

        Ok(self.agent_token_instructions(token, plaintext))
    }

    pub async fn disable_agent_token(&self, org_id: &Id, token_id: &Id) -> Result<ProbeAgentToken> {
        self.repository
            .disable_agent_token(org_id, token_id, TimestampMicros::now())
            .await
    }

    fn ensure_probe_registration_configured(&self) -> Result<()> {
        if self.register_endpoint.is_empty()
            || self.control_endpoint.is_empty()
            || self.probe_ca_certificate_pem.is_empty()
        {
            return Err(Error::unavailable("Probe registration is not configured"));
        }

        Ok(())
    }

    fn agent_token_instructions(
        &self,
        token: ProbeAgentToken,
        plaintext: String,
    ) -> ProbeAgentTokenInstructions {
        let ca_base64 = base64::engine::general_purpose::STANDARD
            .encode(self.probe_ca_certificate_pem.as_bytes());
        let ca_sha256 = hex::encode(Sha256::digest(self.probe_ca_certificate_pem.as_bytes()));

        let command = format!(
            "docker run --rm -v molesignal-probe:/var/lib/molesignal-probe \
             ghcr.io/molesignal/probe-agent:latest register \
             --endpoint {} --token {} --ca-certificate-base64 {}",
            self.register_endpoint, plaintext, ca_base64
        );

        ProbeAgentTokenInstructions {
            token,
            agent_token: plaintext,
            register_endpoint: self.register_endpoint.clone(),
            control_endpoint: self.control_endpoint.clone(),
            ca_certificate_pem: self.probe_ca_certificate_pem.clone(),
            ca_sha256,
            command,
        }
    }
}

fn validate_expires_in(expires_in: i64) -> Result<()> {
    if expires_in != 0 && !(DAY..=3_650 * DAY).contains(&expires_in) {
        return Err(Error::invalid(
            "Agent Token expiry must be between 1 and 3650 days, or 0 for no expiry",
        ));
    }

    Ok(())
}

fn expires_at(now: TimestampMicros, expires_in: i64) -> Option<TimestampMicros> {
    (expires_in > 0).then(|| TimestampMicros(now.0.saturating_add(expires_in)))
}

#[cfg(test)]
mod tests {
    use kernel::time::TimestampMicros;

    use super::{DAY, expires_at, validate_expires_in};

    #[test]
    fn expiry_supports_bounded_and_non_expiring_tokens() {
        let now = TimestampMicros(10);

        assert_eq!(expires_at(now, 0), None);
        assert_eq!(expires_at(now, DAY), Some(TimestampMicros(86_400_000_010)));
        assert!(validate_expires_in(0).is_ok());
        assert!(validate_expires_in(3_650 * DAY).is_ok());
        assert!(validate_expires_in(3_651 * DAY).is_err());
        assert!(validate_expires_in(-DAY).is_err());
    }
}
