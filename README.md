# jpg-time

修复像素蛋糕（Pixel Cake）导出照片时写错的 IPTC 拍摄时间。

## 背景

像素蛋糕等修图 / 相册应用在导出 JPG 时，会把 IPTC 拍摄时间（`IPTC:DateCreated` / `IPTC:TimeCreated`）写成错误的值（例如写成导出时间），与 EXIF 里的真实拍摄时间不一致。这会导致依赖 IPTC 时间进行排序、检索或归档的工具出现错乱。

`jpg-time` 以 EXIF 的 `Composite:SubSecDateTimeOriginal`（含亚秒精度的真实拍摄时间）为准，递归修正目录下所有 JPG 的错误时间。

## 功能

- 递归遍历指定目录（默认当前目录）下的 `.jpg` / `.jpeg` 文件。
- 读取 `Composite:SubSecDateTimeOriginal`（含亚秒精度）作为真实拍摄时间。
- 若图片已存在 IPTC 拍摄时间、且与 EXIF 拍摄时间不一致，则将其修正为拍摄时间，并刷新 IPTC 摘要（`IPTCDigest`）。
- 同时将文件系统时间（mtime；macOS 上还包括创建时间）修正为拍摄时间。
- 使用 Rayon 并行处理，支持进度条。

## 依赖

需要安装 [ExifTool](https://exiftool.org/)，并确保 `exiftool` 在 `PATH` 中。

## 构建

```sh
cargo build --release
```

## 用法

```sh
jpg-time [目录] [选项]
```

### 参数

- `目录`：要处理的目录，默认当前目录。
- `-j, --jobs <N>`：并发线程数，默认 CPU 核心数。

### 示例

```sh
# 处理当前目录
jpg-time

# 处理指定目录
jpg-time /path/to/photos

# 使用 4 个线程处理
jpg-time /path/to/photos --jobs 4
```

## 退出码

- `0`：成功（无失败项）。
- `1`：存在处理失败的文件。
- `2`：目录不存在或无法解析。
- `127`：未找到 exiftool。
