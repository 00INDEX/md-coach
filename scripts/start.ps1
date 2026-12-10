[CmdletBinding()]
param([switch]$Build,[switch]$NoElevate,[switch]$ShowSettings)
$ErrorActionPreference='Stop'
$projectRoot=Split-Path -Parent $PSScriptRoot
$database=Join-Path $projectRoot 'data\cards.json'
$exe=Join-Path $projectRoot 'dist\md-coach.exe'
if(-not (Test-Path -LiteralPath $database)){& (Join-Path $PSScriptRoot 'update-card-db.ps1')}
$codexCommand=Get-Command codex.exe -ErrorAction SilentlyContinue
$codexPath=if($codexCommand){$codexCommand.Source}else{
    $candidates=Get-ChildItem (Join-Path $env:LOCALAPPDATA 'OpenAI\Codex\bin') -Filter codex.exe -File -Recurse -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending
    if($candidates){$candidates[0].FullName}else{$null}
}
# Codex is only needed when it is the selected model service.
$useOpenAi=$false
$configuredSettings=Join-Path $projectRoot 'coach-settings.json'
if(Test-Path -LiteralPath $configuredSettings){
    try {
        $configured=Get-Content -LiteralPath $configuredSettings -Raw -Encoding UTF8 | ConvertFrom-Json
        # Codex is not needed when neither model service is Codex. Read the
        # `services` structure, or the flat keys of earlier versions.
        if($configured.services){
            $mainKind=$configured.services.main.kind
            $fastKind=$configured.services.fast.kind
        } else {
            $mainKind=$configured.provider
            $fastKind=$configured.fast_provider
        }
        $useOpenAi=($mainKind -eq 'openai') -and ($fastKind -ne 'codex')
    } catch {$useOpenAi=$false}
}
if(-not $codexPath -and -not $useOpenAi){throw 'A supported Codex CLI is required (0.153.4, 0.154.0-alpha.6.2 or 0.167.0-alpha.3.2). Install/sign in to Codex first, or set services.main.kind to "openai" in coach-settings.json.'}
if($Build -or -not (Test-Path -LiteralPath $exe)){
    Push-Location -LiteralPath $projectRoot
    try {
        & (Join-Path $PSScriptRoot 'cargo.ps1') -CargoArguments @('build','--release')
        if($LASTEXITCODE -ne 0){throw 'Desktop assistant build failed.'}
        New-Item -ItemType Directory -Path (Split-Path -Parent $exe) -Force | Out-Null
        $metadataText = (& (Join-Path $PSScriptRoot 'cargo.ps1') -CargoArguments @('metadata','--format-version','1','--no-deps') | Out-String)
        if($LASTEXITCODE -ne 0){throw 'Cannot locate Cargo build output.'}
        $metadata = $metadataText | ConvertFrom-Json
        Copy-Item -LiteralPath (Join-Path $metadata.target_directory 'release\md-coach.exe') -Destination $exe -Force
    } finally {Pop-Location}
}
$runtime=Join-Path $projectRoot 'runtime'
New-Item -ItemType Directory -Path $runtime -Force | Out-Null
$launchArgs=@('--root',('"'+$projectRoot+'"'))
if($codexPath){$launchArgs+=@('--codex',('"'+$codexPath+'"'))}
$settingsPath=Join-Path $projectRoot 'coach-settings.json'
if(-not (Test-Path -LiteralPath $settingsPath)){
    # Initialize only this project's file. Existing user choices and unknown
    # fields are never rewritten by the launcher; UI changes use atomic Rust I/O.
    $initialSettings=[ordered]@{model=$null;reasoning_effort=$null;fast_mode=$false;learning_timeout_seconds=600;answer_timeout_seconds=180}
    $settingsTemporary=Join-Path $projectRoot ('.coach-settings-'+[Guid]::NewGuid().ToString('N')+'.tmp')
    try {
        [System.IO.File]::WriteAllText($settingsTemporary,($initialSettings|ConvertTo-Json),[System.Text.UTF8Encoding]::new($false))
        try {[System.IO.File]::Move($settingsTemporary,$settingsPath)} catch {
            if(-not [System.IO.File]::Exists($settingsPath)){throw}
        }
    } finally {
        if([System.IO.File]::Exists($settingsTemporary)){[System.IO.File]::Delete($settingsTemporary)}
    }
}
$settings=Get-Content -LiteralPath $settingsPath -Raw -Encoding UTF8 | ConvertFrom-Json
if(-not $settings.model -and -not $useOpenAi){
    $codexConfig=Join-Path $env:USERPROFILE '.codex\config.toml'
    if(Test-Path -LiteralPath $codexConfig){
        # Read only the established default-model fallback. Do not persist any
        # setting, reasoning level or fast tier into global Codex configuration.
        foreach($line in Get-Content -LiteralPath $codexConfig -Encoding UTF8){
            if($line -match '^model\s*=\s*"([A-Za-z0-9][A-Za-z0-9._:/-]{0,100})"\s*$'){$launchArgs+=@('--model',$Matches[1]);break}
        }
    }
}
if($ShowSettings){$launchArgs+='--settings'}
$start=@{FilePath=$exe;ArgumentList=$launchArgs;WorkingDirectory=$projectRoot;WindowStyle='Hidden';PassThru=$true}
if(-not $NoElevate){$start.Verb='RunAs'}
$app=Start-Process @start
[pscustomobject]@{AssistantPid=$app.Id;Executable=$exe} | ConvertTo-Json
