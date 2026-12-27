import assert from "node:assert/strict";
import { verifyInstaller } from "./verify-signature.mjs";

const PACKAGE_LIMIT = 128 * 1024 * 1024;
const SIGNATURE_LIMIT = 16 * 1024;

function uniqueAsset(assets, suffix, maxSize) {
  const matches = assets.filter((asset) => asset.name.endsWith(suffix));
  assert.equal(matches.length, 1, `必须且只能有一个 ${suffix} 资源`);
  const asset = matches[0];
  assert.equal(asset.state, "uploaded", `资源未完成上传: ${asset.name}`);
  assert.ok(Number.isSafeInteger(asset.size) && asset.size > 0 && asset.size <= maxSize, `资源大小无效: ${asset.name}`);
  assert.ok(!/[\\/]/.test(asset.name), "资源名不能包含路径");
  return asset;
}

function signedPackage(context, suffix, expectedSuffix) {
  const { assets, repo, tag, publicKey, download } = context;
  const asset = uniqueAsset(assets, suffix, PACKAGE_LIMIT);
  assert.ok(asset.name.endsWith(expectedSuffix), `更新包名称与版本或架构不符: ${asset.name}`);
  const signatureAsset = uniqueAsset(assets, `${suffix}.sig`, SIGNATURE_LIMIT);
  assert.equal(signatureAsset.name, `${asset.name}.sig`, "更新包与签名文件名不匹配");
  const bytes = download(asset);
  const signature = download(signatureAsset).toString("utf8").trim();
  verifyInstaller(bytes, signature, publicKey, tag.slice(1));
  const url = `https://github.com/${repo}/releases/download/${encodeURIComponent(tag)}/${encodeURIComponent(asset.name)}`;
  return { bytes, entry: { signature, url } };
}

export function windowsUpdate(context) {
  const { bytes, entry } = signedPackage(context, ".exe", `_${context.tag.slice(1)}_x64-setup.exe`);
  assert.ok(bytes.subarray(0, 2).equals(Buffer.from("MZ")) && bytes.includes(Buffer.from("efbeadde4e756c6c736f6674496e7374", "hex")), "安装包不是客户端支持的 NSIS 格式");
  return entry;
}

export function releasePlatforms(context, localArchive) {
  const windows = windowsUpdate(context);
  const version = context.tag.slice(1);
  const dmg = uniqueAsset(context.assets, ".dmg", PACKAGE_LIMIT);
  assert.ok(dmg.name.endsWith(`_${version}_universal.dmg`), "Mac 安装包名称与版本或架构不符");
  const mac = signedPackage(context, ".app.tar.gz", `-${version}-universal.app.tar.gz`);
  // 本次构建已对解包后的应用执行签名与双架构检查。草稿内的包必须与之逐字节相同。
  assert.ok(mac.bytes.subarray(0, 3).equals(Buffer.from([0x1f, 0x8b, 8])) && mac.bytes.equals(localArchive), "Mac 更新包与本次构建的归档不一致");
  return { "windows-x86_64": windows, "darwin-aarch64": mac.entry, "darwin-x86_64": mac.entry };
}

export function verifyManifest(context, platforms) {
  const asset = uniqueAsset(context.assets, "latest.json", 64 * 1024);
  assert.equal(asset.name, "latest.json", "清单文件名不符");
  const manifest = JSON.parse(context.download(asset).toString("utf8"));
  assert.equal(manifest.version, context.tag.slice(1), "更新清单版本不一致");
  assert.ok(Number.isFinite(Date.parse(manifest.pub_date)), "更新清单日期无效");
  assert.deepEqual(manifest.platforms, platforms, "更新清单必须指向刚刚验证的双平台安装包和签名");
}
