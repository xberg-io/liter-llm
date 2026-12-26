---
description: "Configure Azure client credentials, managed identity, workload identity and certificate auth, AWS Bedrock (API key, STS and the default AWS credential chain), and Vertex AI OAuth2 authentication for liter-llm."
title: "Authentication"
---

Liter-llm supports several enterprise credential flows in addition to plain API keys: Azure client credentials, managed identity, workload identity and certificate credentials; AWS STS web identity or the default AWS credential chain (for Bedrock); and Google Vertex AI service-account OAuth2. Each provider implements the `CredentialProvider` trait, which resolves a fresh credential before each request and caches it until five minutes before expiry.

Feature flags gate each provider at compile time:

| Feature flag          | Provider         | Credential type                                                                |
| --------------------- | ---------------- | ------------------------------------------------------------------------------ |
| `azure-auth`          | Azure OpenAI     | Bearer token (client secret, managed identity, workload identity, certificate) |
| `bedrock-auth`        | AWS Bedrock      | AWS SigV4 credentials (STS web identity)                                       |
| `bedrock-credentials` | AWS Bedrock      | AWS SigV4 credentials from the default AWS chain                               |
| `vertex-auth`         | Google Vertex AI | Bearer token (service-account JWT assertion)                                   |

Enable the relevant flag when adding liter-llm to `Cargo.toml`:

```toml
[dependencies]
liter-llm = { version = "...", features = ["azure-auth", "bedrock-auth", "vertex-auth"] }
```

## Credential resolution

The `CredentialProvider::resolve()` method returns a `Credential` enum:

```rust
pub enum Credential {
    BearerToken(SecretString),
    AwsCredentials {
        access_key_id: SecretString,
        secret_access_key: SecretString,
        session_token: Option<SecretString>,
    },
}
```

All three built-in providers implement read-lock caching with a write-lock refresh. Concurrent callers never trigger redundant token requests.

## Azure AD (client credentials)

`AzureAdCredentialProvider` exchanges a client secret for a bearer token via the Microsoft Identity Platform v2.0 token endpoint. Tokens are cached and refreshed five minutes before expiry.

**Token endpoint:** `{authority}/{tenant}/oauth2/v2.0/token`, where the authority defaults to `https://login.microsoftonline.com`

**Default scope:** `https://cognitiveservices.azure.com/.default` (Azure OpenAI)

### Environment variables

| Variable               | Required | Description                                                                           |
| ---------------------- | -------- | ------------------------------------------------------------------------------------- |
| `AZURE_TENANT_ID`      | yes      | Azure AD tenant ID.                                                                   |
| `AZURE_CLIENT_ID`      | yes      | Application (client) ID.                                                              |
| `AZURE_CLIENT_SECRET`  | yes      | Client secret value.                                                                  |
| `AZURE_AD_TOKEN`       | no       | Static bearer token. When set, skips the OAuth flow entirely.                         |
| `AZURE_AUTHORITY_HOST` | no       | Authority host for sovereign clouds. Defaults to `https://login.microsoftonline.com`. |
| `AZURE_AD_SCOPE`       | no       | OAuth2 scope. Defaults to `https://cognitiveservices.azure.com/.default`.             |

`AZURE_AD_TOKEN` takes precedence. If it is set, none of the other three variables are read.

### Usage

```rust
use liter_llm::auth::azure_ad::AzureAdCredentialProvider;

// From environment variables:
let provider = AzureAdCredentialProvider::from_env()?;

// Explicit credentials:
use secrecy::SecretString;
let provider = AzureAdCredentialProvider::new(
    "my-tenant-id",
    "my-client-id",
    SecretString::from("my-client-secret".to_owned()),
);

// Custom scope and a sovereign authority host:
let provider = AzureAdCredentialProvider::new(tenant, client_id, secret)
    .with_scope("https://custom.scope/.default")
    .with_authority_host("https://login.microsoftonline.us");
```

## Azure managed identity

`AzureManagedIdentityCredentialProvider` authenticates with the identity Azure gives the workload, so no secret is stored in configuration. It uses the App Service / Container Apps `IDENTITY_ENDPOINT` with `IDENTITY_HEADER` when the platform sets them, and the Instance Metadata Service (`169.254.169.254`) otherwise. Tokens are cached and refreshed five minutes before expiry.

| Variable            | Required          | Description                                                               |
| ------------------- | ----------------- | ------------------------------------------------------------------------- |
| `IDENTITY_ENDPOINT` | no                | App Service / Container Apps token endpoint.                              |
| `IDENTITY_HEADER`   | with the endpoint | Header value the identity endpoint requires.                              |
| `AZURE_CLIENT_ID`   | no                | Selects a user-assigned identity.                                         |
| `AZURE_AD_SCOPE`    | no                | OAuth2 scope. Defaults to `https://cognitiveservices.azure.com/.default`. |

```rust
use liter_llm::auth::azure_identity::AzureManagedIdentityCredentialProvider;

let provider = AzureManagedIdentityCredentialProvider::from_env()?;

// Explicit user-assigned identity against IMDS:
let provider = AzureManagedIdentityCredentialProvider::new()
    .with_client_id("my-user-assigned-client-id");
```

The well-known metadata endpoints are the only private addresses the `DenyPrivate` outbound policy lets a credential provider reach, and only on that provider's own client. A caller-controlled endpoint override does not inherit the exemption.

## Azure workload identity

`AzureWorkloadIdentityCredentialProvider` exchanges the federated token projected into `AZURE_FEDERATED_TOKEN_FILE` for an access token, the AKS workload identity flow. The token file is read again on every refresh, so platform rotation is picked up without rebuilding the provider.

| Variable                     | Required | Description                                                               |
| ---------------------------- | -------- | ------------------------------------------------------------------------- |
| `AZURE_TENANT_ID`            | yes      | Azure AD tenant ID.                                                       |
| `AZURE_CLIENT_ID`            | yes      | Application (client) ID of the federated credential.                      |
| `AZURE_FEDERATED_TOKEN_FILE` | yes      | Path to the projected federated token.                                    |
| `AZURE_AUTHORITY_HOST`       | no       | Authority host. Defaults to `https://login.microsoftonline.com`.          |
| `AZURE_AD_SCOPE`             | no       | OAuth2 scope. Defaults to `https://cognitiveservices.azure.com/.default`. |

```rust
use liter_llm::auth::azure_identity::AzureWorkloadIdentityCredentialProvider;

let provider = AzureWorkloadIdentityCredentialProvider::from_env()?;

// Explicit configuration:
let provider = AzureWorkloadIdentityCredentialProvider::new(
    "my-tenant-id",
    "my-client-id",
    "/var/run/secrets/azure/tokens/azure-identity-token",
)
.with_authority_host("https://login.microsoftonline.us");
```

## Azure certificate credentials

`AzureCertificateCredentialProvider` signs a short-lived client assertion with a certificate private key instead of sending a secret. Pass the DER certificate (or a PEM certificate with `from_pem` / `from_pem_files`) and a PKCS#8 private key.

```rust
use liter_llm::auth::azure_identity::AzureCertificateCredentialProvider;
use secrecy::SecretString;

let provider = AzureCertificateCredentialProvider::from_pem_files(
    "my-tenant-id",
    "my-client-id",
    "certificate.pem",
    "certificate-key.pem",
)?;
```

Set the provider on the client config and point `base_url` at your Azure OpenAI deployment endpoint:

```rust
use liter_llm::{ClientConfigBuilder, DefaultClient};
use std::sync::Arc;

let azure_config = ClientConfigBuilder::new("placeholder")
    .base_url("https://<resource>.openai.azure.com/openai/deployments/<deployment>")
    .credential_provider(Arc::new(provider))
    .build();

let azure_client = DefaultClient::new(azure_config, None)?;
```

## AWS Bedrock (API key)

A Bedrock API key (`ABSK...`, issued from the Bedrock console) is read from `AWS_BEARER_TOKEN_BEDROCK` and sent as `Authorization: Bearer <token>`. It needs no signing, so it works with the `bedrock` feature off, and no `CredentialProvider`: the variable is read per request, so a rotated key needs no new client.

With the `bedrock` feature, any access-key, secret or session-token field set explicitly on the client takes precedence, since each falls back to the environment independently; the token takes precedence over `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` in the environment, matching the AWS SDKs. Without the feature an access-key pair cannot sign, so the token is used whatever else is set.

With a `base_url`, the client reads these variables only for a `bedrock/<model>` hint. A bare `bedrock` hint at a `base_url` reads no AWS variable, and the client signs only with keys set on the client config.

## AWS Bedrock (default credential chain)

With the `bedrock-credentials` feature, a Bedrock client that has no static key installs `AwsCredentialChain`. It resolves credentials from the sources an AWS workload already has, in the AWS default order:

1. environment (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, optional `AWS_SESSION_TOKEN`);
2. the shared config and credentials files (`AWS_PROFILE`), including `sso_session` / `sso_start_url` profiles and `credential_process`;
3. web identity (`AWS_WEB_IDENTITY_TOKEN_FILE` with `AWS_ROLE_ARN`), the EKS IRSA flow;
4. container credentials (`AWS_CONTAINER_CREDENTIALS_RELATIVE_URI` or `AWS_CONTAINER_CREDENTIALS_FULL_URI`, including EKS pod identity);
5. EC2 instance metadata (IMDSv2).

The cache refreshes five minutes before the `Expiration` the source returned; the chain never assumes a one-hour lifetime. `AWS_ROLE_DURATION_SECONDS` requests an explicit STS session duration, and is omitted by default so STS applies the role's own limit.

Static credentials keep their existing precedence: an explicit `bedrock_credentials(...)` pair, `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`, or `AWS_BEARER_TOKEN_BEDROCK` suppresses the chain.

```toml
liter-llm = { version = "...", features = ["bedrock", "bedrock-credentials"] }
```

```rust
use liter_llm::{ClientConfigBuilder, DefaultClient};

// No api_key, no bedrock_credentials: the chain is installed automatically.
let config = ClientConfigBuilder::new("")
    .bedrock_region("us-east-1")
    .build();
let client = DefaultClient::new(config, Some("bedrock/anthropic.claude-3-sonnet-20240229-v1:0"))?;
```

The chain uses the crate's outbound policy. Under `DenyPrivate`, the well-known metadata literals (`169.254.169.254`, `169.254.170.2`, `169.254.170.23`) remain reachable so credential fetches work; every other private address is still refused, and a hostname that resolves to a metadata address is not exempt.

## AWS Bedrock (STS web identity)

`WebIdentityCredentialProvider` reads an OIDC JWT from a file, calls the STS `AssumeRoleWithWebIdentity` endpoint, and returns temporary AWS credentials for SigV4 signing. This is the standard flow for EKS pods using IAM Roles for Service Accounts (IRSA).

Temporary credentials are refreshed five minutes before the `Expiration` STS returns. By default no `DurationSeconds` is requested, so STS applies the role's own maximum session duration; `AWS_ROLE_DURATION_SECONDS` requests a specific duration when the role allows it.

:::note[SigV4 signing]
SigV4 request signing is handled by the Bedrock provider crate (`crates/liter-llm/src/provider/bedrock.rs`), not by this credential provider. `WebIdentityCredentialProvider` only supplies the `access_key_id`, `secret_access_key`, and `session_token`.
:::

### Environment variables

| Variable                      | Required | Description                                                       |
| ----------------------------- | -------- | ----------------------------------------------------------------- |
| `AWS_ROLE_ARN`                | yes      | ARN of the IAM role to assume.                                    |
| `AWS_WEB_IDENTITY_TOKEN_FILE` | yes      | Path to the file containing the OIDC JWT.                         |
| `AWS_ROLE_SESSION_NAME`       | no       | Session name. Defaults to `liter-llm-session`.                    |
| `AWS_ROLE_DURATION_SECONDS`   | no       | Session duration to request. Omitted by default (role default).   |
| `AWS_REGION`                  | no       | AWS region. Falls back to `AWS_DEFAULT_REGION`, then `us-east-1`. |
| `AWS_DEFAULT_REGION`          | no       | Fallback region when `AWS_REGION` is not set.                     |

### Usage

```rust
use liter_llm::auth::bedrock_sts::WebIdentityCredentialProvider;

// From standard AWS environment variables (typical for EKS IRSA):
let provider = WebIdentityCredentialProvider::from_env()?;

// Explicit parameters:
let provider = WebIdentityCredentialProvider::new(
    "arn:aws:iam::123456789012:role/MyRole",
    "/var/run/secrets/token",
    "my-session",
    "us-east-1",
);
```

```rust
use liter_llm::{ClientConfigBuilder, DefaultClient};
use std::sync::Arc;

let bedrock_config = ClientConfigBuilder::new("placeholder")
    .base_url("https://bedrock-runtime.us-east-1.amazonaws.com")
    .credential_provider(Arc::new(provider))
    .build();

let bedrock_client = DefaultClient::new(bedrock_config, None)?;
```

## Google Vertex AI (service-account JWT)

`VertexOAuthCredentialProvider` creates a self-signed RS256 JWT from a Google service account key, then exchanges it at `https://oauth2.googleapis.com/token` for an access token (two-legged OAuth / JWT assertion flow). Tokens have a one-hour lifetime and are refreshed five minutes before expiry.

**Default scope:** `https://www.googleapis.com/auth/cloud-platform`

### Environment variables

| Variable                         | Required | Description                                                                 |
| -------------------------------- | -------- | --------------------------------------------------------------------------- |
| `GOOGLE_APPLICATION_CREDENTIALS` | yes      | Path to the service account JSON key file.                                  |
| `VERTEX_AI_SCOPE`                | no       | OAuth2 scope. Defaults to `https://www.googleapis.com/auth/cloud-platform`. |

### Usage

```rust
use liter_llm::auth::vertex_oauth::VertexOAuthCredentialProvider;

// From environment variable (standard ADC path):
let provider = VertexOAuthCredentialProvider::from_env()?;

// From a key file path directly:
use std::path::Path;
let provider = VertexOAuthCredentialProvider::from_key_file(
    Path::new("/path/to/service-account.json")
)?;

// From an already-parsed JSON value:
let json: serde_json::Value = serde_json::from_str(&key_file_contents)?;
let provider = VertexOAuthCredentialProvider::from_service_account_json(&json)?;
```

```rust
use liter_llm::{ClientConfigBuilder, DefaultClient};
use std::sync::Arc;

let vertex_config = ClientConfigBuilder::new("placeholder")
    .base_url("https://us-central1-aiplatform.googleapis.com/v1/projects/my-project/locations/us-central1/publishers/google")
    .credential_provider(Arc::new(provider))
    .build();

let vertex_client = DefaultClient::new(vertex_config, None)?;
```

## Static token provider

For cases where token management is handled externally (short-lived tokens injected by a sidecar, tokens fetched from a secrets manager), use `StaticTokenProvider`:

```rust
use liter_llm::auth::{StaticTokenProvider, CredentialProvider};
use secrecy::SecretString;

let provider = StaticTokenProvider::new(SecretString::from(token_string));
```

`StaticTokenProvider` always returns the same bearer token without any caching or refresh logic.

## Proxy configuration

When using the proxy server, credential providers are configured per `[[models]]` entry. The proxy's built-in providers read the same environment variables listed above; no Rust code is required.

```toml
[[models]]
name = "gpt-4o"
provider_model = "azure/gpt-4o"
api_key = "${AZURE_AD_TOKEN}" # static token

[[models]]
name = "claude-3-opus"
provider_model = "bedrock/anthropic.claude-3-opus-20240229-v1:0"
# AWS credentials read from AWS_ROLE_ARN + AWS_WEB_IDENTITY_TOKEN_FILE

[[models]]
name = "gemini-1.5-pro"
provider_model = "vertex/google/gemini-1.5-pro-001"
# Google credentials read from GOOGLE_APPLICATION_CREDENTIALS
```

See [Proxy Configuration](/server/proxy-configuration/) for the full `[[models]]` field reference.
