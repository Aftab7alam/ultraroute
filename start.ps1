$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

$envFile = Join-Path $PSScriptRoot "backend\.env"
$lines = [System.IO.File]::ReadAllLines($envFile)
$changed = $false

for ($i = 0; $i -lt $lines.Length; $i++) {
  $match = [regex]::Match($lines[$i], '^\s*(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(.*)$')
  if (-not $match.Success) {
    continue
  }

  $value = $match.Groups[2].Value.Trim()
  $secretMatch = [regex]::Match($value, '^\$\{\{secret\((\d+)\)\}\}$')
  if ($secretMatch.Success) {
    $bytes = New-Object byte[] ([int]$secretMatch.Groups[1].Value)
    $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
    try {
      $rng.GetBytes($bytes)
    } finally {
      $rng.Dispose()
    }
    $secret = -join ($bytes | ForEach-Object { $_.ToString("x2") })
    $lines[$i] = $match.Groups[1].Value + "=" + $secret
    $changed = $true
  }
}

if ($changed) {
  [System.IO.File]::WriteAllLines($envFile, $lines, (New-Object System.Text.UTF8Encoding($false)))
}

for ($i = 0; $i -lt $lines.Length; $i++) {
  $line = $lines[$i].Trim()
  if (-not $line -or $line.StartsWith("#")) {
    continue
  }

  $match = [regex]::Match($line, '^(?:export\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(.*)$')
  if (-not $match.Success) {
    throw "Invalid environment entry at backend/.env line $($i + 1)."
  }

  $name = $match.Groups[1].Value
  $existingValue = [Environment]::GetEnvironmentVariable($name, "Process")
  if (-not [string]::IsNullOrEmpty($existingValue)) {
    continue
  }
  $value = $match.Groups[2].Value.Trim()
  if ($value.StartsWith('"') -or $value.StartsWith("'")) {
    $quote = $value.Substring(0, 1)
    $closingQuote = $value.LastIndexOf($quote)
    $trailing = if ($closingQuote -ge 0) { $value.Substring($closingQuote + 1).Trim() } else { "" }
    if ($closingQuote -gt 0 -and (-not $trailing -or $trailing.StartsWith("#"))) {
      $value = $value.Substring(1, $closingQuote - 1)
    }
  } else {
    $value = [regex]::Replace($value, '\s+#.*$', '').TrimEnd()
  }
  [Environment]::SetEnvironmentVariable($name, $value, "Process")
}

& npm run dev
exit $LASTEXITCODE
