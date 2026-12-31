# Paste this file in Azure Cloud Shell (PowerShell) for a read-only preview.
# The separate -Apply command grants reads to the signed-in user. The Cosmos
# reader can read documents in inventory. Keep this test database empty.
function Set-HexDbCosmosTestAccess {
    [CmdletBinding()]
    param([switch] $Apply)

    $ErrorActionPreference = 'Stop'
    $context = Get-AzContext
    $subscription = $context.Subscription.Id
    $guid = '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
    if ($context.Subscription.Name -ne 'Azure subscription 1' -or $subscription -notmatch $guid) {
        throw 'STOP | Select Azure subscription 1 first.'
    }
    $group = 'rg-hexdb-337-test'
    $groupId = "/subscriptions/$subscription/resourceGroups/$group"
    $account = '<cosmos-account>'
    $inference = '<inference-account>'
    if ($account.StartsWith('<') -or $inference.StartsWith('<')) {
        throw 'STOP | Set the test account and its companion inference account names first.'
    }
    $cosmosId = "$groupId/providers/Microsoft.DocumentDB/databaseAccounts/$account"
    $inferenceId = "$groupId/providers/Microsoft.InferenceService/inferenceAccounts/$inference"
    $readerId = "$cosmosId/sqlRoleDefinitions/00000000-0000-0000-0000-000000000001"
    $roleName = "HexDB 337 List Containers - $account"
    $action = 'Microsoft.InferenceService/inferenceAccounts/mcp/cosmosDb/tools/listCollections/read'

    function Invoke-HexDbTestAz {
        param([string] $Step, [string[]] $Arguments, [switch] $ActiveContext, [switch] $WaitForRole)
        if (-not $ActiveContext) { $Arguments += @('--subscription', $subscription) }
        # Keep CLI output local. Surface only a short error code and the failed step.
        $PSNativeCommandUseErrorActionPreference = $false
        for ($attempt = 0; ; $attempt++) {
            $result = az @Arguments --only-show-errors --output json 2>&1
            if ($LASTEXITCODE -eq 0) {
                $json = ($result | Where-Object { $_ -is [string] }) -join "`n"
                if (-not $json) { throw "STOP | $Step returned no result." }
                try { return ($json | ConvertFrom-Json) }
                catch { throw "STOP | $Step returned invalid JSON." }
            }
            $code = "CLI exit $LASTEXITCODE"
            $errorText = $result -join ' '
            if ($errorText -match '\b(RoleDefinitionDoesNotExist|RoleDefinitionNotFound|RoleDefinitionWithSameNameExists|RoleAssignmentExists|AuthorizationFailed|Forbidden|InvalidRoleDefinitionId|InvalidScope|PrincipalNotFound|BadRequest|RequestDisallowedByPolicy)\b') {
                $code = $Matches[1]
            } elseif ($errorText -match 'unrecognized arguments') { $code = 'unsupported CLI argument' }
            if (-not $WaitForRole -or $attempt -ge 12 -or
                $code -notin @('RoleDefinitionDoesNotExist','RoleDefinitionNotFound')) {
                throw "STOP | $Step | $code"
            }
            Write-Host 'Waiting for Azure to recognize the new role...'
            Start-Sleep -Seconds 10
        }
    }

    # These two calls use the current CLI context. The directory command rejects --subscription.
    $active = Invoke-HexDbTestAz 'CLI context' @('account','show','--query','{id:id}') -ActiveContext
    if ($active.id -ne $subscription) { throw 'STOP | CLI and PowerShell subscriptions differ.' }
    $user = Invoke-HexDbTestAz 'Signed-in user' @('ad','signed-in-user','show','--query','{id:id}') -ActiveContext
    $principal = $user.id
    if ($principal -notmatch $guid) { throw 'STOP | Could not identify the signed-in user.' }
    $resources = @(Invoke-HexDbTestAz 'Test resources' @('resource','list','-g',$group,'--query','[].{id:id,location:location}'))
    if ($cosmosId -notin $resources.id -or -not ($resources | Where-Object {
        $_.id -eq $inferenceId -and $_.location -eq 'eastus2'
    })) { throw 'STOP | Could not confirm the Cosmos DB and East US 2 inference accounts.' }
    $containers = @(Get-AzCosmosDBSqlContainer -ResourceGroupName $group -AccountName $account -DatabaseName inventory -DefaultProfile $context)
    if ($containers.Count -ne 1 -or $containers[0].Name -cne 'orders') {
        throw 'STOP | Expected only orders in inventory.'
    }

    $cosmosArgs = @('-g',$group,'-a',$account)
    $dataScopes = @('/dbs/inventory', "$cosmosId/dbs/inventory")
    function Test-HexDbDatabaseRead {
        $rows = @(Invoke-HexDbTestAz 'Database assignments' (@('cosmosdb','sql','role','assignment','list') + $cosmosArgs + @(
            '--query', "[?principalId=='$principal'].{role:roleDefinitionId,scope:scope}"
        )))
        return [bool]($rows | Where-Object {
            $_.scope -in ($dataScopes + @('/', $cosmosId, "$cosmosId/")) -and
            $_.role -match '(^|/)00000000-0000-0000-0000-00000000000[12]$'
        })
    }
    function Test-HexDbListAssignment {
        $rows = @(Invoke-HexDbTestAz 'MCP assignments' @(
            'role','assignment','list','--scope',$inferenceId,'--assignee-object-id',$principal,
            '--fill-principal-name','false','--fill-role-definition-name','false'
        ))
        return [bool]($rows | Where-Object {
            $_.principalId -eq $principal -and $_.scope -eq $inferenceId -and
            ($_.roleDefinitionId -split '/')[-1] -eq $role.name -and -not $_.condition
        })
    }
    function Assert-HexDbListRole {
        # Never modify a pre-existing role or assign a role with broader access.
        if ($role.name -notmatch $guid -or $role.roleName -ne $roleName -or
            ($role.assignableScopes -join ',') -ne $groupId -or @($role.permissions).Count -ne 1 -or
            $role.permissions[0].actions -or $role.permissions[0].notActions -or
            $role.permissions[0].notDataActions -or ($role.permissions[0].dataActions -join ',') -ne $action) {
            throw 'STOP | Unexpected custom role definition. It was not assigned.'
        }
    }
    $roles = @(Invoke-HexDbTestAz 'Custom role lookup' @('role','definition','list','--scope',$groupId,'--name',$roleName))
    if ($roles.Count -gt 1) { throw 'STOP | Ambiguous custom role.' }
    $role = $roles[0]
    if ($role) { Assert-HexDbListRole }
    $hasData = Test-HexDbDatabaseRead
    $hasList = $role -and (Test-HexDbListAssignment)
    if ($hasData -and $hasList) { return 'ASSIGNMENTS CONFIRMED | inventory reader access | listCollections' }
    if (-not $Apply) {
        Write-Host "PREVIEW ONLY | Signed-in user | $group | $account"
        if (-not $hasData) { Write-Host 'Add Cosmos DB Built-in Data Reader on inventory only (includes documents).' }
        if (-not $role) { Write-Host "Create $roleName for this resource group." }
        if (-not $hasList) { Write-Host 'Allow only listCollections on the East US 2 inference account.' }
        return 'Set-HexDbCosmosTestAccess -Apply'
    }

    if (-not $role) {
        Write-Host 'Creating the container-list role...'
        $definition = @{
            Name = $roleName
            Description = 'List containers through Hosted MCP for the temporary HexDB 3.3.7 test.'
            IsCustom = $true
            AssignableScopes = @($groupId)
            Actions = @()
            NotActions = @()
            DataActions = @($action)
            NotDataActions = @()
        }
        $file = [System.IO.Path]::GetTempFileName()
        try {
            $definition | ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $file -Encoding utf8
            $role = Invoke-HexDbTestAz 'Custom role creation' @('role','definition','create','--role-definition',$file)
        } finally {
            Remove-Item -LiteralPath $file
        }
        Assert-HexDbListRole
    }
    if (-not $hasList) {
        Write-Host 'Assigning listCollections on the inference account...'
        $null = Invoke-HexDbTestAz 'MCP assignment' @(
            'role','assignment','create','--scope',$inferenceId,'--role',$role.name,
            '--assignee-object-id',$principal,'--assignee-principal-type','User'
        ) -WaitForRole
    }
    if (-not $hasData) {
        Write-Host 'Assigning the data reader on inventory...'
        $null = Invoke-HexDbTestAz 'Database assignment' (@('cosmosdb','sql','role','assignment','create') + $cosmosArgs + @(
            '--role-definition-id',$readerId,'--principal-id',$principal,'--scope','/dbs/inventory'
        ))
    }
    Write-Host 'Checking both assignments in Azure...'
    for ($attempt = 0; $attempt -lt 7; $attempt++) {
        if ($attempt) { Start-Sleep -Seconds 10 }
        if ((Test-HexDbDatabaseRead) -and (Test-HexDbListAssignment)) {
            return 'ASSIGNMENTS CONFIRMED | inventory reader access | listCollections'
        }
    }
    'STOP | Assignments submitted. Run the preview again in a few minutes to check propagation.'
}

Set-HexDbCosmosTestAccess
