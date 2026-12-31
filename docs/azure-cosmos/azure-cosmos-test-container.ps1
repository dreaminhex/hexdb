# Paste this whole file into Azure Cloud Shell (PowerShell) to preview.
# Run the printed command separately to create only the missing test objects.
# This uses Azure resource metadata. It never reads keys or inserts documents.
function New-HexDbCosmosTestContainer {
    [CmdletBinding()]
    param([switch] $Create)

    $ErrorActionPreference = 'Stop'
    $context = Get-AzContext
    if ($context.Subscription.Name -ne 'Azure subscription 1') {
        throw 'STOP | Select Azure subscription 1 in Cloud Shell first.'
    }
    $scope = @{
        ResourceGroupName = 'rg-hexdb-337-test'
        AccountName = '<cosmos-account>'
        DefaultProfile = $context
    }
    if ($scope.AccountName.StartsWith('<')) { throw 'STOP | Set your Cosmos DB test account name first.' }
    $database = 'inventory'
    $container = 'orders'
    $account = Get-AzResource -ResourceGroupName $scope.ResourceGroupName -Name $scope.AccountName `
        -ResourceType 'Microsoft.DocumentDB/databaseAccounts' -ApiVersion '2025-10-15' `
        -ExpandProperties -DefaultProfile $context
    $settings = $account.Properties
    if ($settings.provisioningState -ne 'Succeeded' -or $settings.enableFreeTier -ne $true -or
        $settings.capacity.totalThroughputLimit -ne 1000 -or @($settings.locations).Count -ne 1 -or
        ($settings.locations[0].locationName -replace ' ') -ne 'eastus') {
        throw 'STOP | Could not verify the East US free-tier account and its 1,000 RU/s cap.'
    }

    $databases = @(Get-AzCosmosDBSqlDatabase @scope)
    if ($databases.Count -gt 1 -or ($databases.Count -and $databases[0].Name -cne $database)) {
        throw 'STOP | Unexpected database in the test account. No changes requested.'
    }
    $containers = @()
    if ($databases.Count) {
        $containers = @(Get-AzCosmosDBSqlContainer @scope -DatabaseName $database)
    }
    if (-not $containers.Count) {
        if (-not $Create) {
            Write-Host "PREVIEW ONLY | $($scope.AccountName) | $database/$container | /id | Manual 400 RU/s"
            return 'New-HexDbCosmosTestContainer -Create'
        }
        if (-not $databases.Count) {
            Write-Host "Creating $database without shared throughput..."
            $null = New-AzCosmosDBSqlDatabase @scope -Name $database
        }
        Write-Host "Creating $container at 400 RU/s and checking the result..."
        $null = New-AzCosmosDBSqlContainer @scope -DatabaseName $database -Name $container `
            -PartitionKeyKind Hash -PartitionKeyPath '/id' -Throughput 400
        $containers = @(Get-AzCosmosDBSqlContainer @scope -DatabaseName $database)
    }
    if ($containers.Count -ne 1 -or $containers[0].Name -cne $container -or
        ($containers[0].Resource.PartitionKey.Paths -join ',') -cne '/id') {
        throw 'STOP | Expected only inventory/orders with partition key /id. Inspect it before proceeding.'
    }
    $offer = Get-AzCosmosDBSqlContainerThroughput @scope -DatabaseName $database -Name $container
    if ($offer.Throughput -ne 400 -or $offer.AutoscaleSettings.MaxThroughput -gt 0) {
        throw 'STOP | Could not verify manual throughput of 400 RU/s. Check the container in Azure.'
    }
    'CONTAINER READY | inventory/orders | /id | Manual 400 RU/s'
}

New-HexDbCosmosTestContainer
