# Cloud workload identity (2.8 step 9)

Hexes on AWS and Azure can use the identity of the machine or pod they run on instead of long-lived keys, for AWS KMS, Azure Key Vault and S3 (point-in-time restore, the audit archive, `hexdb restore`).

## Where credentials come from

One module, `hexdb_core::cloud_identity`, in the order the providers' SDKs use:

- AWS: environment keys; web identity token (EKS IRSA) via STS AssumeRoleWithWebIdentity; the container credentials endpoint (ECS, EKS Pod Identity); EC2 instance profile via IMDSv2.
- Azure (scope `https://vault.azure.net`): client secret; federated token (AKS workload identity); `IDENTITY_ENDPOINT` (App Service, Container Apps); VM managed identity (IMDS). `AZURE_CLIENT_ID` picks a user-assigned identity.

Temporary credentials are cached in memory until five minutes before they expire. Environment keys are read on every use. Nothing is logged or stored; `Debug` never shows a secret or a token.

## Decisions

- **No new settings.** Empty `access_key_id` and `secret_access_key` mean "this hex's identity". An access key without a secret still turns the feature off, as before.
- **AWS endpoints only for S3.** Ambient credentials are used only for `https://*.amazonaws.com` (and `.com.cn`) endpoints. Other S3-compatible stores don't take AWS role credentials, and nothing is signed with the role for a host that isn't AWS's.
- **No fencing on identity failures.** A failure to get credentials (metadata service down, STS or Entra ID unreachable or refusing) is `KmsError::Unreachable`, never `Refused`. Only the key service's own answer can fence a hex as revoked. Before 2.8, a refused Entra ID client secret counted as a revoked key; it no longer does.
- **Child processes** (the restore and history drills) inherit the environment and reach the same metadata endpoints, so they need nothing passed to them.
- **Least privilege is the operator's.** The manual gives the minimal permissions: `kms:Encrypt`/`kms:Decrypt`; for the audit archive, `s3:PutObject` and `s3:GetBucketObjectLockConfiguration` only.

## Tests

Unit tests cover parsing STS, container, IMDS and Entra answers, token expiry, and the endpoint rule. The managed-keys integration tests (mock KMS and Key Vault with environment keys) still pass. A live test on EC2, EKS and an Azure VM needs cloud accounts and is left to the user.
