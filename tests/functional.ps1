# functional.ps1 — 18 functional tests for windd
# Run from any directory; uses windd.exe from target/release/
$ErrorActionPreference = 'Stop'

$here = Split-Path -Parent $PSCommandPath
$root = Split-Path -Parent $here
$exe = Join-Path $root 'target\release\windd.exe'

if (-not (Test-Path $exe)) {
    Write-Error "windd.exe not found at $exe. Run 'cargo build --release' first." -ErrorAction Continue
    exit 1
}

$pass = 0
$fail = 0
$results = @()

function Test($name, $expected, $actual) {
    if ($expected -eq $actual) {
        $script:pass++
        $script:results += "PASS  $name"
    } else {
        $script:fail++
        $script:results += "FAIL  $name (expected: $expected, got: $actual)"
    }
}

$work = Join-Path ([System.IO.Path]::GetTempPath()) ("windd-functional-{0}" -f $PID)
New-Item -ItemType Directory -Force -Path $work | Out-Null
Push-Location $work
try {
    # Setup: create test input if missing
    if (-not (Test-Path "test_input.bin")) {
        $bytes = New-Object byte[] 1048576
        for ($i = 0; $i -lt 1048576; $i++) { $bytes[$i] = $i % 256 }
        [System.IO.File]::WriteAllBytes("$PWD\test_input.bin", $bytes)
    }

    # --- Test 1: basic copy ---
    & $exe "if=test_input.bin" "of=out1.bin" "bs=1M" "count=1" "status=none" 2>&1 | Out-Null
    Test "1. basic copy (1M)" "1048576" (Get-Item out1.bin).Length

    # --- Test 2: bs=512 ---
    & $exe "if=test_input.bin" "of=out2.bin" "bs=512" "count=1" "status=none" 2>&1 | Out-Null
    Test "2. bs=512 count=1" "512" (Get-Item out2.bin).Length

    # --- Test 3: bs=4M ---
    & $exe "if=test_input.bin" "of=out3.bin" "bs=4M" "count=1" "status=none" 2>&1 | Out-Null
    Test "3. bs=4M count=1" "1048576" (Get-Item out3.bin).Length

    # --- Test 4: count=5 bs=1K ---
    & $exe "if=test_input.bin" "of=out4.bin" "bs=1K" "count=5" "status=none" 2>&1 | Out-Null
    Test "4. count=5 bs=1K" "5120" (Get-Item out4.bin).Length

    # --- Test 5: skip=1 bs=512 ---
    & $exe "if=test_input.bin" "of=out5.bin" "bs=512" "skip=1" "count=1" "status=none" 2>&1 | Out-Null
    Test "5. skip=1 bs=512" "512" (Get-Item out5.bin).Length
    # Verify content: should be bytes 512-1023 of input
    $expectedBytes = New-Object byte[] 512
    $actualBytes = New-Object byte[] 512
    [Array]::Copy([System.IO.File]::ReadAllBytes("$PWD\test_input.bin"), 512, $expectedBytes, 0, 512)
    [Array]::Copy([System.IO.File]::ReadAllBytes("$PWD\out5.bin"), 0, $actualBytes, 0, 512)
    $contentOk = $true
    for ($i = 0; $i -lt 512; $i++) { if ($expectedBytes[$i] -ne $actualBytes[$i]) { $contentOk = $false; break } }
    Test "5a. skip content correct" "True" $contentOk

    # --- Test 6: seek=1 bs=512 ---
    & $exe "if=test_input.bin" "of=out6.bin" "bs=512" "seek=1" "count=1" "status=none" 2>&1 | Out-Null
    Test "6. seek=1 bs=512 (size=1024)" "1024" (Get-Item out6.bin).Length

    # --- Test 7: conv=swab ---
    # Create short input with known bytes
    $swabIn = New-Object byte[] 4
    $swabIn[0] = 0x41; $swabIn[1] = 0x42; $swabIn[2] = 0x43; $swabIn[3] = 0x44
    [System.IO.File]::WriteAllBytes("$PWD\swab_in.bin", $swabIn)
    & $exe "if=swab_in.bin" "of=swab_out.bin" "bs=4" "conv=swab" "status=none" 2>&1 | Out-Null
    $swabOut = [System.IO.File]::ReadAllBytes("$PWD\swab_out.bin")
    Test "7. conv=swab byte0" "66" $swabOut[0]   # 0x42
    Test "7a. conv=swab byte1" "65" $swabOut[1]   # 0x41
    Test "7b. conv=swab byte2" "68" $swabOut[2]  # 0x44
    Test "7c. conv=swab byte3" "67" $swabOut[3]  # 0x43

    # --- Test 8: conv=ucase ---
    # Create input with mixed case ASCII
    $ucaseIn = New-Object byte[] 6
    $ucaseIn[0] = 0x61; $ucaseIn[1] = 0x62; $ucaseIn[2] = 0x63  # abc
    $ucaseIn[3] = 0x41; $ucaseIn[4] = 0x42; $ucaseIn[5] = 0x43  # ABC
    [System.IO.File]::WriteAllBytes("$PWD\ucase_in.bin", $ucaseIn)
    & $exe "if=ucase_in.bin" "of=ucase_out.bin" "bs=6" "conv=ucase" "status=none" 2>&1 | Out-Null
    $ucaseOut = [System.IO.File]::ReadAllBytes("$PWD\ucase_out.bin")
    $allUpper = $true
    for ($i = 0; $i -lt 6; $i++) { if ($ucaseOut[$i] -ne [char]::ToUpper([char]$ucaseIn[$i])) { $allUpper = $false; break } }
    Test "8. conv=ucase all uppercase" "True" $allUpper

    # --- Test 9: conv=lcase ---
    & $exe "if=ucase_in.bin" "of=lcase_out.bin" "bs=6" "conv=lcase" "status=none" 2>&1 | Out-Null
    $lcaseOut = [System.IO.File]::ReadAllBytes("$PWD\lcase_out.bin")
    $allLower = $true
    for ($i = 0; $i -lt 6; $i++) { if ($lcaseOut[$i] -ne [char]::ToLower([char]$ucaseIn[$i])) { $allLower = $false; break } }
    Test "9. conv=lcase all lowercase" "True" $allLower

    # --- Test 10: conv=sync ---
    # Read with bs=512 but input is only 300 bytes → should pad to 512
    if (-not (Test-Path "test_short.bin")) {
        $shortBytes = New-Object byte[] 300
        for ($i = 0; $i -lt 300; $i++) { $shortBytes[$i] = $i % 256 }
        [System.IO.File]::WriteAllBytes("$PWD\test_short.bin", $shortBytes)
    }
    & $exe "if=test_short.bin" "of=sync_out.bin" "bs=512" "conv=sync" "status=none" 2>&1 | Out-Null
    Test "10. conv=sync pads to bs" "512" (Get-Item sync_out.bin).Length

    # --- Test 11: conv=notrunc ---
    # First write 1M to file, then write 512 bytes with notrunc
    & $exe "if=test_input.bin" "of=notrunc_test.bin" "bs=1M" "count=1" "status=none" 2>&1 | Out-Null
    # Create small input
    $smallIn = New-Object byte[] 512
    for ($i = 0; $i -lt 512; $i++) { $smallIn[$i] = 0xFF }
    [System.IO.File]::WriteAllBytes("$PWD\small_in.bin", $smallIn)
    & $exe "if=small_in.bin" "of=notrunc_test.bin" "bs=512" "count=1" "conv=notrunc" "status=none" 2>&1 | Out-Null
    Test "11. conv=notrunc preserves size" "1048576" (Get-Item notrunc_test.bin).Length
    # Verify first 512 bytes are 0xFF
    $notruncBytes = [System.IO.File]::ReadAllBytes("$PWD\notrunc_test.bin")
    $firstOk = $true
    for ($i = 0; $i -lt 512; $i++) { if ($notruncBytes[$i] -ne 0xFF) { $firstOk = $false; break } }
    Test "11a. conv=notrunc content correct" "True" $firstOk

    # --- Test 12: conv=sparse ---
    # Create input with all-zero block followed by data
    $sparseIn = New-Object byte[] 4096
    for ($i = 2048; $i -lt 4096; $i++) { $sparseIn[$i] = ($i % 256) }
    [System.IO.File]::WriteAllBytes("$PWD\sparse_in.bin", $sparseIn)
    & $exe "if=sparse_in.bin" "of=sparse_out.bin" "bs=512" "conv=sparse" "status=none" 2>&1 | Out-Null
    Test "12. conv=sparse size" "4096" (Get-Item sparse_out.bin).Length
    # Verify content
    $sparseOut = [System.IO.File]::ReadAllBytes("$PWD\sparse_out.bin")
    $sparseOk = $true
    for ($i = 0; $i -lt 4096; $i++) { if ($sparseOut[$i] -ne $sparseIn[$i]) { $sparseOk = $false; break } }
    Test "12a. conv=sparse content correct" "True" $sparseOk

    # --- Test 13: conv=excl ---
    # File should not be overwritten
    & $exe "if=test_input.bin" "of=excltest.bin" "bs=512" "count=1" "status=none" 2>&1 | Out-Null
    $exclResult = & $exe "if=test_input.bin" "of=excltest.bin" "bs=512" "count=1" "conv=excl" "status=none" 2>&1
    $exclFailed = $LASTEXITCODE -ne 0
    Test "13. conv=excl fails on existing" "True" $exclFailed

    # --- Test 14: ibs != obs (TWOBUFS) ---
    & $exe "if=test_input.bin" "of=twobufs_out.bin" "ibs=512" "obs=1024" "count=5" "status=none" 2>&1 | Out-Null
    Test "14. ibs=512 obs=1024 count=5" "2560" (Get-Item twobufs_out.bin).Length

    # --- Test 15: status=none suppresses output ---
    $noneOutput = & $exe "if=test_input.bin" "of=stat_none.bin" "bs=1M" "count=1" "status=none" 2>&1
    Test "15. status=none no output" "" ($noneOutput -join "").Trim()

    # --- Test 16: --help ---
    $helpOutput = & $exe "--help" 2>&1
    $hasHelp = $helpOutput -match "Usage:"
    Test "16. --help shows usage" "True" ($hasHelp.Count -gt 0)

    # --- Test 17: --version ---
    $verOutput = & $exe "--version" 2>&1
    $hasVer = $verOutput -match "windd"
    Test "17. --version shows version" "True" ($hasVer.Count -gt 0)

    # --- Test 18: bs=1 (single byte blocks) ---
    & $exe "if=test_input.bin" "of=bs1_out.bin" "bs=1" "count=10" "status=none" 2>&1 | Out-Null
    Test "18. bs=1 count=10" "10" (Get-Item bs1_out.bin).Length

    # Print results
    Write-Host ""
    Write-Host "===== FUNCTIONAL TEST RESULTS ====="
    foreach ($r in $results) { Write-Host $r }
    Write-Host ""
    Write-Host "Passed: $pass / $($pass + $fail)"
    if ($fail -gt 0) { Write-Host "FAILED: $fail tests" ; exit 1 }
    else { Write-Host "ALL TESTS PASSED"; exit 0 }
} finally {
    Pop-Location
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
