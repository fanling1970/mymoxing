# 显卡使用率 / 已用显存采样：每 1.5 秒输出一行 JSON，由程序常驻读取
# 使用率按 LUID 汇总（同一引擎类型跨进程求和，再取各引擎类型的最大值，接近任务管理器的口径）

# 程序每次读取都会刷新这个心跳文件；超过 60 秒没人读就退出，不在后台空转
$ping = Join-Path $env:TEMP 'mymoxing-gpu-usage.ping'
$started = Get-Date
[Console]::OutputEncoding = [Text.Encoding]::UTF8
while ($true) {
  try {
    $eng = @(Get-CimInstance Win32_PerfFormattedData_GPUPerformanceCounters_GPUEngine -ErrorAction SilentlyContinue)
    $mem = @(Get-CimInstance Win32_PerfFormattedData_GPUPerformanceCounters_GPUAdapterMemory -ErrorAction SilentlyContinue)
    $luids = @{}
    $order = @()
    foreach ($e in $eng) {
      if (([string]$e.Name) -notmatch 'luid_(0x[0-9A-Fa-f]+_0x[0-9A-Fa-f]+)_phys_\d+_eng_\d+_engtype_(\w+)') { continue }
      $luid = $Matches[1].ToUpper()
      $type = $Matches[2]
      if (-not $luids.ContainsKey($luid)) {
        $luids[$luid] = @{}
        $order += $luid
      }
      $u = 0.0
      [void][double]::TryParse([string]$e.UtilizationPercentage, [ref]$u)
      if (-not $luids[$luid].ContainsKey($type)) { $luids[$luid][$type] = 0.0 }
      $luids[$luid][$type] = $luids[$luid][$type] + $u
    }
    $rows = @()
    foreach ($k in $order) {
      $util = 0.0
      foreach ($v in $luids[$k].Values) { if ([double]$v -gt $util) { $util = [double]$v } }
      if ($util -gt 100) { $util = 100 }
      $used = [uint64]0
      foreach ($m in $mem) {
        if (([string]$m.Name).ToUpper().Contains($k)) { $used = [uint64]$m.DedicatedUsage }
      }
      $rows += [pscustomobject]@{ luid = $k; util = [math]::Round($util, 1); used = $used }
    }
    $json = [pscustomobject]@{ adapters = @($rows) } | ConvertTo-Json -Depth 4 -Compress
  } catch {
    $json = '{"adapters":[]}'
  }
  [Console]::Out.WriteLine($json)
  [Console]::Out.Flush()
  if (Test-Path $ping) {
    if (((Get-Date) - (Get-Item $ping).LastWriteTime).TotalSeconds -gt 60) { break }
  } elseif (((Get-Date) - $started).TotalSeconds -gt 120) {
    break
  }
  Start-Sleep -Milliseconds 1500
}
