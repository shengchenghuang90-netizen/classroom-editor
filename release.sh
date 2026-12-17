#!/usr/bin/env bash
set -euo pipefail

# 用法：./release.sh 0.1.1 "這次更新的說明"
VER="${1:-}"
NOTES="${2:-修正與體驗優化}"
REPO="shengchenghuang90-netizen/classroom-editor"

if [ -z "$VER" ]; then
  echo "用法：./release.sh <版本號> [更新說明]"
  echo "範例：./release.sh 0.1.1 \"新增台語辨識規則與自動更新\""
  exit 1
fi

VER="${VER#v}"
cd "$(dirname "$0")"

# 1. 更新版本號（Cargo.toml 與 tauri.conf.json）
python3 - "$VER" <<'EOF'
import sys, re, json
ver = sys.argv[1]
p1 = "src-tauri/Cargo.toml"
s1 = open(p1).read()
s1 = re.sub(r'(?m)^version = "[^"]+"', f'version = "{ver}"', s1, count=1)
open(p1, "w").write(s1)

p2 = "src-tauri/tauri.conf.json"
d2 = json.load(open(p2))
d2["version"] = ver
json.dump(d2, open(p2, "w"), ensure_ascii=False, indent=2)
EOF

# 2. 確保 Git 與遠端 Repo 就緒
if [ ! -d ".git" ]; then
  git init -b main
fi
if ! gh repo view "$REPO" >/dev/null 2>&1; then
  gh repo create "$REPO" --public --description "課堂剪輯 App（macOS / Windows 自動更新）"
fi
if ! git remote get-url origin >/dev/null 2>&1; then
  git remote add origin "https://github.com/$REPO.git"
fi

# 3. 提交並推送 tag，觸發 GitHub Actions 自動同時編譯 Windows (.exe) + macOS (.zip)
git add -A
git commit -m "Release v$VER: $NOTES" || true
git push -u origin main
git tag -f "v$VER"
git push -f origin "v$VER"

# 4. 預先建立或更新 Release 說明文字（檔案將由 GitHub Actions 自動上傳）
if gh release view "v$VER" --repo "$REPO" >/dev/null 2>&1; then
  gh release edit "v$VER" --repo "$REPO" --notes "$NOTES"
else
  gh release create "v$VER" --repo "$REPO" --title "課堂剪輯 v$VER" --notes "$NOTES"
fi

echo "✓ 已推送 v$VER！GitHub Actions 正在雲端自動編譯 Windows 與 macOS 安裝檔："
echo "  https://github.com/$REPO/actions"
echo "  完成後老師點 App 內「檢查更新」或執行「安裝課堂剪輯.bat」即可安裝。"
