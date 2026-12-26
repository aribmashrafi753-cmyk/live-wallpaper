param([string]$Name = "live-wallpaper", [int]$Seconds = 15)
$p = Get-Process $Name -ErrorAction Stop | Select-Object -First 1
$start = $p.TotalProcessorTime
Start-Sleep -Seconds $Seconds
$p.Refresh()
$cpu = ($p.TotalProcessorTime - $start).TotalSeconds / $Seconds / [Environment]::ProcessorCount * 100
"CPU (whole PC): {0:N2}%   Memory: {1:N0} MB" -f $cpu, ($p.PrivateMemorySize64 / 1MB)
