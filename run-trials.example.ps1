<#
.SYNOPSIS
    Drive a matrix of quest trials through the headless questprobe.

.DESCRIPTION
    Worked example, not a shipped harness. For each trial it generates a
    scenario, runs questprobe against a live world and records the verdict.

    Everything site-specific is an argument or comes out of the probe config:
    no server paths, database credentials or character names are baked in.

    The sequence per trial is-- destroy any stale instance that would block the
    new one, reload quests, clear the character's lockout, zone into the trial,
    talk the giver through its prompts, optionally spawn the fight target, then
    hail and run the completion check.

.PARAMETER Config
    The probe's JSON config (host, ports, account, character). Keep it outside
    the repository; probe.example.json shows the shape.

.PARAMETER DbConfig
    Optional EQEmu world config JSON (the one with a "server.database" section).
    Supplied together with -Mysql and -CharacterId, it lets the runner destroy
    dynamic zones the character still leads, which otherwise block a rerun.

.PARAMETER CharacterId
    Character id that leads the trial instances. Only used by the cleanup query.

.EXAMPLE
    ./run-trials.example.ps1 -Config ./probe.json

.EXAMPLE
    ./run-trials.example.ps1 -Config ./probe.json -DbConfig ../world.json -CharacterId 39
#>
[CmdletBinding()]
param(
    [string]$Probe = (Join-Path $PSScriptRoot 'target/release/questprobe.exe'),
    [Parameter(Mandatory)][string]$Config,
    [string]$Zone = 'provinggrounds',
    [string]$Instance = '0',
    [string]$VersionPrefix = 'mpg_',
    [string]$ScenarioPath = (Join-Path $PSScriptRoot 'scenario-trials.json'),
    [string]$SummaryPath = (Join-Path $PSScriptRoot 'run-trials-summary.log'),
    [string]$DbConfig,
    [string]$Mysql = 'mysql',
    [int]$CharacterId
)

$ErrorActionPreference = 'Stop'

# The character named in the probe config is also the one whose lockouts and
# instances get cleared, so the two can never drift apart.
$probeConfig = Get-Content -LiteralPath $Config -Raw | ConvertFrom-Json
$character = $probeConfig.character

# name = instance version suffix, sphere = which projection offers the trial,
# npc_id = fight target to spawn when the trial needs one.
$trials = @(
    @{ name = 'Efficiency';     sphere = 'Arcana';  phrase = 'efficiency';     master = 'Master_of_Efficiency';   expedition = 'Proving Grounds: The Mastery of Efficiency' },
    @{ name = 'Specialization'; sphere = 'Arcana';  phrase = 'specialization'; master = 'Master_of_Specialization'; expedition = 'Proving Grounds: The Mastery of Specialization'; npc_id = 307007 },
    @{ name = 'Weaponry';       sphere = 'Body';    phrase = 'weaponry';       master = 'Master_of_Weaponry';     expedition = 'Proving Grounds: The Mastery of Weaponry' },
    @{ name = 'Endurance';      sphere = 'Body';    phrase = 'endurance';      master = 'Ansdaicher_the_Ancient'; expedition = 'Proving Grounds: The Mastery of Endurance'; npc_id = 305007 },
    @{ name = 'Fear';           sphere = 'Mind';    phrase = 'fear';           master = 'Master_of_Fear';         expedition = 'Proving Grounds: The Mastery of Fear' },
    @{ name = 'Hatred';         sphere = 'Mind';    phrase = 'hatred';         master = 'Master_of_Hate';         expedition = 'Proving Grounds: The Mastery of Hatred'; npc_id = 304017 },
    @{ name = 'Destruction';    sphere = 'Power';   phrase = 'destruction';    master = 'Master_of_Destruction';  expedition = 'Proving Grounds: The Mastery of Destruction' },
    @{ name = 'Corruption';     sphere = 'Power';   phrase = 'corruption';     master = 'Huhn-Abram';             expedition = 'Proving Grounds: The Mastery of Corruption'; npc_id = 309006 },
    @{ name = 'Ingenuity';      sphere = 'Realms';  phrase = 'ingenuity';      master = 'Master_of_Ingenuity';    expedition = 'Proving Grounds: The Mastery of Ingenuity' },
    @{ name = 'Adaptation';     sphere = 'Realms';  phrase = 'adaptation';     master = 'Master_of_Adaptation';   expedition = 'Proving Grounds: The Mastery of Adaptation'; npc_id = 308010 },
    @{ name = 'Subversion';     sphere = 'Tactics'; phrase = 'subversion';     master = 'Master_of_Subversion';   expedition = 'Proving Grounds: The Mastery of Subversion' },
    @{ name = 'Foresight';      sphere = 'Tactics'; phrase = 'foresight';      master = 'Master_of_Foresight';    expedition = 'Proving Grounds: The Mastery of Foresight'; npc_id = 306019 }
)

function Get-StaleDynamicZones {
    if (-not $DbConfig -or -not $CharacterId) { return @() }

    $database = (Get-Content -LiteralPath $DbConfig -Raw | ConvertFrom-Json).server.database
    $query = "SELECT id FROM dynamic_zones WHERE leader_id = $CharacterId"

    # MYSQL_PWD keeps the password out of the process list and the shell history.
    $previous = $env:MYSQL_PWD
    try {
        $env:MYSQL_PWD = $database.password
        $rows = & $Mysql -h $database.host -P $database.port -u $database.username -N $database.db -e $query
    }
    finally {
        $env:MYSQL_PWD = $previous
    }

    $rows | ForEach-Object { "$_".Trim() } | Where-Object { $_ -match '^\d+$' }
}

"trial run $(Get-Date -Format o)" | Set-Content -LiteralPath $SummaryPath

foreach ($trial in $trials) {
    $steps = @()

    foreach ($zoneId in (Get-StaleDynamicZones)) {
        $steps += @{ npc = ''; say = @("#dz destroy $zoneId"); listen_secs = 5 }
    }

    $steps += @{ npc = ''; say = @('#reload quest'); listen_secs = 8 }
    $steps += @{ npc = ''; say = @('#dz lockouts remove ' + $character + ' "' + $trial.expedition + '"'); listen_secs = 5 }
    $steps += @{ npc = ''; say = @("#gmzone $Zone $Instance $VersionPrefix$($trial.name)"); listen_secs = 12 }
    $steps += @{ npc = "Projection_of_$($trial.sphere)"; say = @('hail', $trial.phrase); listen_secs = 8 }
    $steps += @{ npc = "Projection_of_$($trial.sphere)"; say = @('ready'); listen_secs = 14 }

    if ($trial.npc_id) {
        $steps += @{ npc = ''; say = @("#npctypespawn $($trial.npc_id)"); listen_secs = 6 }
    }

    $steps += @{ npc = $trial.master; say = @('hail', 'begin'); listen_secs = 8 }
    $steps += @{ npc = $trial.master; say = @('test_flag'); listen_secs = 6 }

    @{ steps = $steps } | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $ScenarioPath

    $log = Join-Path $PSScriptRoot "run-trials-$($trial.name).log"
    & $Probe --config $Config --scenario $ScenarioPath *>&1 | Out-File -LiteralPath $log -Encoding utf8

    # questprobe prints ALL PASS only when every expectation held, and exits
    # non-zero otherwise, so either signal is enough here.
    $passed = Select-String -LiteralPath $log -Pattern 'ALL PASS' -Quiet
    $failures = (Select-String -LiteralPath $log -Pattern 'FAIL step|Error:' | ForEach-Object { $_.Line }) -join ' | '
    "$($trial.name): pass=$passed failures=$failures" | Add-Content -LiteralPath $SummaryPath
}

Get-Content -LiteralPath $SummaryPath
