# Azure Cosmos DB for NoSQL

The test lists container names in `inventory`. With the example setup,
**Explore** and a direct read both return just `orders`. Neither reads
documents. If you already have a suitable account, skip provisioning
and use the permission table to check your own setup.

**Stop before creating resources if the account requires firewall isolation.**
Review Microsoft's [Hosted MCP preview limitations](https://learn.microsoft.com/en-us/azure/cosmos-db/gen-ai/hosted-mcp-server#preview-limitations).
The preview also enables Semantic Reranker. Standard Cosmos DB charges
can apply. A [free-tier account](https://learn.microsoft.com/en-us/azure/cosmos-db/free-tier)
has usage limits, and a throughput cap does not cap all costs.

## Prepare an empty test database

Use **PowerShell** in Azure Cloud Shell. The examples target `Azure subscription 1`,
resource group `rg-hexdb-337-test`, **East US** for Cosmos DB and **East US 2**
for Hosted MCP. Check the active subscription and adapt these values consistently
in your copies. Replace `<cosmos-account>` with a unique test account name.
Use a dedicated group and leave the database empty.

**Run one file at a time. Stop after each preview.** Only run the separate
command it prints if you intend to make those changes. Investigate any
`STOP` message before proceeding.

1. Paste the [account preview](azure-cosmos-test-account.ps1). Check the
   group and region. The printed deployment command creates a group or
   reuses an empty group you created for this test. It can register
   `Microsoft.DocumentDB`. Wait for `ACCOUNT READY` with a verified
   single-region free-tier account and 1,000 RU/s cap.
2. If `Microsoft.InferenceService` is unregistered, have a subscription
   administrator review and register it under **Resource providers**.
   Registration affects the subscription. The preview leaves it unchanged.
3. Paste the [container preview](azure-cosmos-test-container.ps1). After
   review, the printed command creates `inventory` without shared throughput
   and `orders` with partition key `/id` at a manual 400 RU/s. Check for
   `CONTAINER READY`.
4. In the Azure portal open the account's **AI Capabilities → Hosted MCP**.
   Follow [Microsoft's setup guide](https://learn.microsoft.com/en-us/azure/cosmos-db/gen-ai/hosted-mcp-server-setup)
   to enable it. Wait until active. Copy the **Endpoint** and find the
   companion inference account in the resource group. Its name and region
   can differ from the database account. Use its actual name for
   `<inference-account>` in the access scripts.

## Check access for the identity that will sign in

Run the [read-only access check](azure-cosmos-check-access.ps1). It checks
direct Cosmos grants and inference permissions. Group membership or a custom
Cosmos role may also give access. If the result is `Unknown`, resolve the
check before assigning roles.

| Scope | Required access |
|---|---|
| Cosmos DB database `/dbs/inventory` | **Cosmos DB Built-in Data Reader** also permits reading documents in this database. |
| Companion inference account | Check existing management access first. Microsoft's **Inference Account Operator** can also modify and delete the account. |
| Same companion | The [listCollections data action](https://learn.microsoft.com/en-us/azure/cosmos-db/gen-ai/hosted-mcp-server#tool-permissions) permits listing containers. |

For the isolated example, paste the [grant preview](azure-cosmos-test-access.ps1)
only after checking management access. It can add the database reader and
create a custom role named `HexDB 337 List Containers - <cosmos-account>`
for the test group. The role grants only `listCollections` on the companion
when assigned. It adds no management access. Record which grants are new
before running the printed command. Wait for `ASSIGNMENTS CONFIRMED`.

## Sign in and check the connection

Use a short-lived Microsoft Entra token for
`https://dbinference.azure.com/.default`. If Cloud Shell reports an
unsupported MSI audience, leave Cloud Shell signed in. Check the active
subscription's directory there with this read-only command.

```powershell
az account show --query tenantId --output tsv
```

On a local PC use a separate [Azure CLI profile](https://learn.microsoft.com/en-us/cli/azure/azure-cli-configuration)
and [sign in to that directory](https://learn.microsoft.com/en-us/cli/azure/authenticate-azure-cli-interactively).
Specifying the tenant also avoids signing in to an unrelated directory
such as Microsoft Services. Replace `<tenant-id>` before running this command.

```powershell
az login --tenant '<tenant-id>' --scope 'https://dbinference.azure.com/.default' --output none
```

Use [az account get-access-token](https://learn.microsoft.com/en-us/cli/azure/account#az-account-get-access-token)
with the same `--scope` and your test `--subscription`. Its output contains
a secret. Pass only the `accessToken` value to **Microsoft Entra access token**
through a private credential entry workflow. Keep tokens out of chat, command
history, logs and screenshots. The signed-in user can have broader rights.

Choose **Azure Cosmos DB** and paste the portal's Hosted MCP URL into
**MCP endpoint**. Expect `https://<account>.<region>.dbinference.azure.com/mcp/cosmosdb`.
Enter `inventory` under **Databases**.
[Connect and approve](../README.md#check-the-connection) `cosmos.containers`.
The live server advertised `list_collections`. HexDB also recognizes
`listCollections` and `list_containers`.

Select **Explore → Container names** and compare with this direct read.

```json
{"operation":"cosmos.containers","input":{"database":"inventory"}}
```

The single-container example returns this content.

```json
{"database":"inventory","containers":["orders"],"truncated":false}
```

## Retire the Azure test

1. Delete the test connection in HexDB and remove the isolated local CLI
   profile. Leave unrelated sign-ins intact.
2. On the companion's **Access control (IAM)** page, [remove only the test
   role assignment](https://learn.microsoft.com/en-us/azure/role-based-access-control/role-assignments-remove).
   If the custom role was created here and has no other users, remove its
   [role definition](https://learn.microsoft.com/en-us/azure/role-based-access-control/custom-roles#find-role-assignments-to-delete-a-custom-role)
   before deleting the group. Leave pre-existing grants in place.
3. If you added the database reader, check the principal, role and database
   scope in the [Cosmos SQL role assignments](https://learn.microsoft.com/en-us/cli/azure/cosmosdb/sql/role/assignment).
   Remove only the assignment created for this test.
4. Review the resources before deleting anything. If the group is dedicated
   to this disposable test, retire the test resources and verify that both
   accounts are gone. Leave shared resources and subscription-wide provider
   registration decisions to the subscription administrator.
