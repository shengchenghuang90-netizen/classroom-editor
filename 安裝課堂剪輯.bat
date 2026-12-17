@echo off
chcp 65001 >nul
title 安裝「課堂剪輯」最新版
echo ==========================================
echo   正在從 GitHub 下載「課堂剪輯」最新版...
echo ==========================================
echo.
powershell -NoProfile -ExecutionPolicy Bypass -Command ^
  "$ErrorActionPreference = 'Stop';" ^
  "$repo = 'shengchenghuang90-netizen/classroom-editor';" ^
  "$rel = Invoke-RestMethod -Uri ('https://api.github.com/repos/' + $repo + '/releases/latest') -Headers @{ 'User-Agent' = 'classroom-editor-installer' };" ^
  "$asset = $rel.assets | Where-Object { $_.name -match '\.exe$' } | Select-Object -First 1;" ^
  "if (-not $asset) { Write-Host '找不到 Windows 安裝檔，請確認 GitHub Release 已建置完成。'; pause; exit 1 };" ^
  "$dst = Join-Path ([Environment]::GetFolderPath('Desktop')) $asset.name;" ^
  "Write-Host ('版本：' + $rel.tag_name + '，下載中...');" ^
  "Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $dst;" ^
  "Write-Host '下載完成，正在啟動安裝程式...';" ^
  "Start-Process -FilePath $dst"
if %errorlevel% neq 0 (
  echo.
  echo 下載過程發生問題，請確認網路連線後重試。
  pause
)
