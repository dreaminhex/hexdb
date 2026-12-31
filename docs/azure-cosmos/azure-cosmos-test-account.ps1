# Paste this whole file into Azure Cloud Shell (PowerShell) for a read-only preview.
# To deploy, run the printed command separately in the same shell. Only reuse
# an empty group you made for this test. Deployment creates the group if missing
# and one empty NoSQL account.
# The deployment can register Microsoft.DocumentDB on the subscription.
# No containers, keys, role assignments or hosted MCP service are requested.
function New-HexDbCosmosTestAccount {
    [CmdletBinding()]
    param(
        [ValidateSet('UseEmptyGroup', 'CreateGroup')]
        [string] $Deploy
    )

    $ErrorActionPreference = 'Stop'
    $subscription = 'Azure subscription 1'
    $group = 'rg-hexdb-337-test'
    $account = '<cosmos-account>'
    if ($account.StartsWith('<')) { throw 'STOP | Set your unique Cosmos DB test account name first.' }
    $region = 'East US'
    $type = 'Microsoft.DocumentDB/databaseAccounts'
    $version = '2025-10-15'

    $context = Get-AzContext
    if ($context.Subscription.Name -ne $subscription) {
        throw "STOP | Select $subscription in Cloud Shell first."
    }
    function Get-HexDbTestGroupState {
        $found = Get-AzResourceGroup -DefaultProfile $context | Where-Object ResourceGroupName -EQ $group
        if (-not $found) { return 'New' }

        $resources = @(Get-AzResource -ResourceGroupName $group -DefaultProfile $context)
        $deployments = @(Get-AzResourceGroupDeployment -ResourceGroupName $group -DefaultProfile $context)
        $hasAccount = [bool]($resources | Where-Object {
            $_.ResourceType -eq $type -and $_.Name -eq $account
        })
        Write-Host "GROUP CHECK | $group | $($found.ProvisioningState) | Resources $($resources.Count) | Deployments $($deployments.Count) | Test account found $hasAccount"
        if ($deployments.Count) {
            Write-Host "Deployment states | $(($deployments.ProvisioningState | Sort-Object -Unique) -join ', ')"
        }
        if ($found.ProvisioningState -ne 'Succeeded' -or $resources.Count -or $deployments.Count) {
            throw 'STOP | Inspect this group before proceeding. No changes requested.'
        }
        return 'Empty'
    }
    $groupState = Get-HexDbTestGroupState
    $existing = Get-AzResource -ResourceType $type -ExpandProperties
    if ($existing | Where-Object { $_.Properties.enableFreeTier -eq $true }) {
        throw 'STOP | This subscription already has a Cosmos DB free-tier account.'
    }
    $location = Get-AzCosmosDBLocation | Where-Object Name -EQ $region
    if ($location.Properties.Status -ne 'Online' -or
        $location.Properties.IsSubscriptionRegionAccessAllowedForRegular -ne $true) {
        throw "STOP | Azure did not confirm access to $region without availability zones."
    }
    $provider = Get-AzResourceProvider -ProviderNamespace Microsoft.InferenceService
    $state = $provider.RegistrationState | Select-Object -First 1
    if (-not $state) {
        throw 'STOP | Azure did not return a registration status for Microsoft.InferenceService.'
    }
    Write-Host "Hosted MCP provider | $state (unchanged)"
    Write-Host "$subscription | $group | $account | $region"
    Write-Host 'NoSQL | Free tier | 1,000 RU/s cap | Single region | No containers'
    $action = if ($groupState -eq 'Empty') { 'UseEmptyGroup' } else { 'CreateGroup' }
    if (-not $Deploy) {
        Write-Host 'PREVIEW ONLY | No resources requested'
        return "New-HexDbCosmosTestAccount -Deploy $action"
    }
    if ($Deploy -ne $action) {
        throw 'STOP | The group does not match the selected action. Run the preview again.'
    }

    $template = @{
        '$schema' = 'https://schema.management.azure.com/schemas/2019-04-01/deploymentTemplate.json#'
        contentVersion = '1.0.0.0'
        resources = @(@{
            type = $type
            apiVersion = $version
            name = $account
            location = $region
            kind = 'GlobalDocumentDB'
            properties = @{
                databaseAccountOfferType = 'Standard'
                enableFreeTier = $true
                capacity = @{ totalThroughputLimit = 1000 }
                consistencyPolicy = @{ defaultConsistencyLevel = 'Session' }
                minimalTlsVersion = 'Tls12'
                locations = @(@{
                    locationName = $region
                    failoverPriority = 0
                    isZoneRedundant = $false
                })
            }
        })
    }
    if ((Get-HexDbTestGroupState) -ne $groupState) {
        throw 'STOP | The resource group changed during the checks. No changes requested.'
    }
    if ($groupState -eq 'New') {
        $null = New-AzResourceGroup -Name $group -Location $region -DefaultProfile $context
    }
    Write-Host "Deploying $account in $region. This can take a few minutes. Check $group > Deployments > hexdb-337-account for progress."
    $deployment = New-AzResourceGroupDeployment -ResourceGroupName $group -Name 'hexdb-337-account' `
        -TemplateObject $template -Mode Incremental -DefaultProfile $context
    if ($deployment.ProvisioningState -ne 'Succeeded') {
        throw "STOP | Check the deployment in $group. Do not retry without inspecting it."
    }

    Write-Host 'Checking the deployed account, free tier and throughput cap...'
    $resource = Get-AzResource -ResourceGroupName $group -ResourceType $type -Name $account `
        -ApiVersion $version -ExpandProperties -DefaultProfile $context
    $settings = $resource.Properties
    if ($settings.enableFreeTier -ne $true -or $settings.capacity.totalThroughputLimit -ne 1000 -or
        $settings.provisioningState -ne 'Succeeded' -or @($settings.locations).Count -ne 1 -or
        ($settings.locations[0].locationName -replace ' ') -ne ($region -replace ' ')) {
        throw "STOP | Check $account in Azure. The account settings could not be verified."
    }
    "ACCOUNT READY | $($settings.locations[0].locationName) | Free tier verified | 1,000 RU/s cap"
}

New-HexDbCosmosTestAccount
