# Paste the whole file into Azure Cloud Shell (PowerShell). Read-only.
# Only the summary is intended for sharing. No keys or access tokens are requested.
& {
    $ErrorActionPreference = 'Stop'
    $context = Get-AzContext
    $subscription = $context.Subscription.Id
    if ($context.Subscription.Name -ne 'Azure subscription 1' -or
        $subscription -notmatch '^[0-9a-f-]{36}$') {
        throw 'STOP | Select Azure subscription 1 in Cloud Shell first.'
    }

    function Read-HexDbAzure {
        param([string] $Check, [string[]] $Arguments, [switch] $ActiveContext)
        if (-not $ActiveContext) { $Arguments += @('--subscription', $subscription) }
        $reason = 'CLI invocation failed'
        try {
            $json = az @Arguments --only-show-errors --output json 2>$null
            if ($LASTEXITCODE -ne 0) {
                $reason = "CLI exit $LASTEXITCODE"
                throw 'Command failed'
            }
            $reason = 'missing or invalid JSON'
            if (-not $json) { throw 'No result' }
            ($json -join "`n") | ConvertFrom-Json
        } catch {
            # Never forward raw CLI errors or response bodies to the shared summary.
            $failure = [System.InvalidOperationException]::new("STOP | Could not check $Check ($reason). No permissions changed.")
            $failure.Data['SafeSummary'] = "$Check, $reason"
            throw $failure
        }
    }

    $group = 'rg-hexdb-337-test'
    $account = '<cosmos-account>'
    $inference = '<inference-account>'
    if ($account.StartsWith('<') -or $inference.StartsWith('<')) {
        throw 'STOP | Set the test account and its companion inference account names first.'
    }
    $base = "/subscriptions/$subscription/resourceGroups/$group/providers"
    $cosmosId = "$base/Microsoft.DocumentDB/databaseAccounts/$account"
    $type = 'Microsoft.InferenceService/inferenceAccounts'
    $inferenceId = "$base/$type/$inference"
    $resources = @(Read-HexDbAzure 'test group' @('resource', 'list', '-g', $group, '--query', '[].{id:id,location:location}'))
    $target = @($resources | Where-Object { $_.id -eq $inferenceId -and $_.location -eq 'eastus2' })
    if ($target.Count -ne 1 -or $cosmosId -notin $resources.id) {
        throw 'STOP | Could not match both the Cosmos DB account and its East US 2 companion.'
    }

    function Test-HexDbDirectRead {
        # The tenant-level signed-in-user command does not accept --subscription.
        # Check the CLI default without changing it before using the Graph identity.
        $active = Read-HexDbAzure 'active CLI subscription' @(
            'account', 'show', '--query', '{id:id}'
        ) -ActiveContext
        if ($active.id -ne $subscription) { return 'Unknown (CLI subscription mismatch)' }
        $user = Read-HexDbAzure 'signed-in user' @(
            'ad', 'signed-in-user', 'show', '--query', '{id:id}'
        ) -ActiveContext
        $principal = $user.id
        if ($principal -notmatch '^[0-9a-f-]{36}$') { return 'Unknown (no user ID)' }
        $assignments = @(Read-HexDbAzure 'Cosmos DB data roles' @(
            'cosmosdb', 'sql', 'role', 'assignment', 'list', '-g', $group, '-a', $account,
            '--query', "[?principalId=='$principal'].{role:roleDefinitionId,scope:scope}"
        ))
        return [bool]($assignments | Where-Object {
            $_.scope -in @('/', $cosmosId, "$cosmosId/", '/dbs/inventory', "$cosmosId/dbs/inventory") -and
            $_.role -match '(^|/)00000000-0000-0000-0000-00000000000[12]$'
        })
    }
    try {
        $directRead = Test-HexDbDirectRead
    } catch {
        # The inference checks use the caller's permissions and need no object ID.
        $detail = $_.Exception.Data['SafeSummary']
        if (-not $detail) { $detail = 'data role check failed' }
        $directRead = "Unknown ($detail)"
    }

    $provider = Read-HexDbAzure 'registered MCP actions' @(
        'provider', 'operation', 'show', '--namespace', 'Microsoft.InferenceService'
    )
    $tools = "$type/mcp/cosmosDb"
    $list = "$tools/tools/listCollections/read"
    $operations = @($provider.operations) + @(foreach ($rt in $provider.resourceTypes) { $rt.operations })
    $registered = [bool]($operations | Where-Object { $_.isDataAction -eq $true -and $_.name -eq $list })
    $permissions = Read-HexDbAzure 'inference permissions' @(
        'rest', '--method', 'get', '--uri',
        "$inferenceId/providers/Microsoft.Authorization/permissions?api-version=2022-04-01"
    )
    if ($permissions.nextLink -or $null -eq $permissions.value) {
        throw 'STOP | Incomplete inference permissions response.'
    }
    # Check exclusions within each permission block. Actual calls still need a live test.
    function Test-HexDbAction {
        param([string] $Action, [switch] $Data)
        foreach ($block in $permissions.value) {
            if ($block.condition) { continue }
            $allow = if ($Data) { $block.dataActions } else { $block.actions }
            $exclude = if ($Data) { $block.notDataActions } else { $block.notActions }
            if (($allow | Where-Object { $Action -like $_ }) -and
                -not ($exclude | Where-Object { $Action -like $_ })) { return $true }
        }
        return $false
    }

    $allTools = Test-HexDbAction "$tools/read" -Data
    $canList = $allTools -or (Test-HexDbAction $list -Data)
    'ACCESS CHECK | No changes requested'
    "Direct Cosmos reader or contributor covering inventory | $directRead"
    "Inference management | Read $(Test-HexDbAction "$type/read") | Write $(Test-HexDbAction "$type/write") | Delete $(Test-HexDbAction "$type/delete")"
    "MCP | List action registered $registered | List allowed $canList | All read tools $allTools"
}
