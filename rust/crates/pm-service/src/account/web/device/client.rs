use super::{DeviceGrant, Exchange};
use crate::account::web::{GitHubApiError, GitHubOAuthClient};
use serde_json::Value;

impl GitHubOAuthClient {
    async fn device_form(
        &self,
        url: &str,
        fields: &[(&str, &str)],
    ) -> Result<Value, GitHubApiError> {
        let response = self
            .http
            .post(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, "ProofMesh")
            .form(fields)
            .send()
            .await
            .map_err(|_| GitHubApiError::Unavailable)?;
        Self::read_json(response).await
    }

    pub(in crate::account::web) async fn request_device_code(
        &self,
    ) -> Result<DeviceGrant, GitHubApiError> {
        let value = self
            .device_form(
                "https://github.com/login/device/code",
                &[("client_id", &self.client_id)],
            )
            .await?;
        if value["error"] == "device_flow_disabled" {
            return Err(GitHubApiError::DeviceFlowDisabled);
        }
        let code = |key: &str| {
            value[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or(GitHubApiError::Unavailable)
        };
        let seconds = |key: &str| {
            value[key]
                .as_u64()
                .filter(|v| (1..=3600).contains(v))
                .ok_or(GitHubApiError::Unavailable)
        };
        Ok(DeviceGrant {
            device_code: code("device_code")?,
            user_code: code("user_code")?,
            expires_in: seconds("expires_in")?,
            interval: seconds("interval")?,
        })
    }

    pub(in crate::account::web) async fn exchange_device_code(
        &self,
        code: &str,
    ) -> Result<Exchange, GitHubApiError> {
        let value = self
            .device_form(
                "https://github.com/login/oauth/access_token",
                &[
                    ("client_id", &self.client_id),
                    ("device_code", code),
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                ],
            )
            .await?;
        match value["error"].as_str() {
            Some("authorization_pending") => Ok(Exchange::Pending),
            Some("slow_down") => Ok(Exchange::SlowDown),
            Some(_) => Ok(Exchange::Denied),
            None => {
                let token = value["access_token"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or(GitHubApiError::Unavailable)?;
                Ok(Exchange::Approved(self.profile(token).await?))
            }
        }
    }
}
