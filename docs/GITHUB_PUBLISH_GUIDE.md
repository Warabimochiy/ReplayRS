# GitHub 公開ガイド（ReplayRS）

このドキュメントは、現在のローカルプロジェクト（`ReplayRS v2.0.0`）を **個人情報・ローカル専用パス・大容量バイナリを一切混入させず**、クリーンに GitHub へ公開し、初回リリース（`v2.0.0`）を作成する手順をまとめたものです。

---

## 1. 事前のプライバシー＆除外チェック

`.gitignore` により、以下は Git にコミットされないよう自動除外されています：

- `/.cargo/config.toml`（ローカル PC 固有の `llvm-mingw` 絶対パスを含むため除外。代わりに `.cargo/config.toml.example` を公開）
- `/target/`（Cargo ビルド中間ファイル）
- `/ReplayRS.exe`・`/dist/`（実行ファイル・インストーラーは Git 履歴には入れず、**GitHub Releases** に添付して配布）
- `config.toml`・`diagnostic.log`・`*.mp4`・`portable.txt` 等

> **注意**: Git を使わずブラウザからフォルダごとドラッグ＆アップロードする場合は `.gitignore` が効かないため、上記のファイル／フォルダは**絶対にアップロードしないでください**。Git コマンドでの公開を強く推奨します。

---

## 2. Git と GitHub CLI のインストール（未導入の場合）

この PC に `git` / `gh` が未導入の場合は、PowerShell で以下を実行してインストールできます（インストール後、PowerShell を開き直してください）：

```powershell
winget install --id Git.Git -e --source winget
winget install --id GitHub.cli -e --source winget
```

Git のユーザー名・メールアドレスを未設定の場合は設定します（GitHub のプライバシー保護用メールアドレス `...@users.noreply.github.com` の使用がおすすめです）：

```powershell
git config --global user.name "YourName"
git config --global user.email "your-id+username@users.noreply.github.com"
```

---

## 3. 初回コミット作成（ローカル確認）

プロジェクトフォルダで以下を実行し、**公開されるファイル一覧**を必ず確認します：

```powershell
cd <ReplayRS のプロジェクトフォルダパス>

git init -b main
git status
```

`git status` の一覧に **`.cargo/config.toml` / `ReplayRS.exe` / `dist/` / `target/` が含まれていないこと** を確認したら、ステージング＆コミットします：

```powershell
git add .
git status --short
git commit -m "feat: initial public release of ReplayRS v2.0.0"
```

---

## 4. GitHub リポジトリの作成とプッシュ

### 方法 A: GitHub CLI (`gh`) を使う場合（最短）

```powershell
# 初回のみ GitHub ログイン
gh auth login

# Public リポジトリを作成してプッシュ（まずは Private で確認したい場合は --private に変更）
gh repo create ReplayRS --public --source=. --remote=origin --push `
  --description "Ultra-lightweight zero-copy GPU hardware instant replay & screen recorder for Windows (Rust)"
```

### 方法 B: GitHub Web 画面から作成する場合

1. https://github.com/new を開き、リポジトリ名（例: `ReplayRS`）を入力して作成します（**README / .gitignore / License は追加しない**で空リポジトリを作成）。
2. 表示された URL を使ってプッシュします：

```powershell
git remote add origin https://github.com/<あなたのユーザー名>/ReplayRS.git
git push -u origin main
```

---

## 5. GitHub Releases (`v2.0.0`) の公開

このプロジェクトには **2 通りのリリース方法** を用意しています：

### 方法 A: GitHub Actions で自動ビルド＆リリース（推奨）
`.github/workflows/release.yml` を配置済みのため、タグをプッシュするだけで GitHub 上の Windows ランナーが x64/x86 ビルド・`ReplayRS-Setup.exe`・ポータブル ZIP・`SHA256SUMS.txt` を自動生成して Release を公開します：

```powershell
git tag -a v2.0.0 -m "ReplayRS v2.0.0"
git push origin v2.0.0
```

### 方法 B: 手元でビルド済みの `dist\ReplayRS-Setup.exe` を直接添付する場合
ローカルでビルド済みの `dist\ReplayRS-Setup.exe` を添付したい場合は、SHA-256 を生成して `gh release create`（または Web UI の Releases → Draft a new release）でアップロードできます：

```powershell
Get-FileHash .\dist\ReplayRS-Setup.exe -Algorithm SHA256
gh release create v2.0.0 .\dist\ReplayRS-Setup.exe --title "ReplayRS v2.0.0" --notes-file CHANGELOG.md
```

---

## 6. おすすめのリポジトリ設定（コピペ用）

- **Repository Name**: `ReplayRS`
- **Description**:
  `Ultra-lightweight zero-copy GPU hardware instant replay & screen recorder for Windows, written in Rust`
- **Topics**:
  `rust`, `windows`, `screen-recorder`, `instant-replay`, `dxgi`, `wgc`, `direct3d11`, `media-foundation`, `wasapi`, `gpu-encoding`, `hevc`, `av1`
- **LICENSE 確認**:
  デフォルトで `MIT License`（`Copyright (c) 2026 ReplayRS Contributors`）を配置しています。著作権者名を変更したい場合や Apache-2.0 / GPL-3.0 へ変更したい場合は、プッシュ前に `LICENSE` と `Cargo.toml` を編集してください。
