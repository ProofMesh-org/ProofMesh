## 变更摘要

<!-- 简述本 PR 完成了哪些变更。 -->

<!-- 正式发布 PR 在上线后补充独立服务端、自动升级通道和节点覆盖情况。清单见 https://github.com/ProofMesh-org/ProofMesh/blob/dev/deploy/production/README.md#发布记录 -->

## 关联 Issue

<!--
完整覆盖某个 Issue 的全部需求时，在此写 Closes #XX（也可写 close #XX）。
只覆盖部分需求或只完成子项时，写 Refs #XX（也可写“关联 #XX”），并注明仍待完成的需求。
涉及多个 Issue 时，逐个填写编号和对应关键词。
-->

## 验证结果

<!-- 记录以下命令的执行结果。 -->

- `pytest -q`
- `cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-rust-layers`
- `cargo test --manifest-path rust/Cargo.toml --workspace`

## 提交检查

<!-- 逐项检查。若某项不适用，请注明。 -->

- [ ] PR 聚焦一个独立问题或 Issue。未完工或仅供讨论时设为 **Draft**，就绪后转 **Ready for review**。
- [ ] 若来自 Fork，已勾选 **Allow edits by maintainers**。
- [ ] 完整覆盖的 Issue 已写明 `Closes #XX`，部分覆盖的 Issue 已写 `Refs #XX` 并注明缺口。
- [ ] 已在仓库根目录运行 `pytest -q`、`cargo run --quiet --locked --manifest-path rust/Cargo.toml -p pm-tools --bin check-rust-layers` 与相关 `cargo test` 检查。
- [ ] 未引入第三方运行时依赖，未硬编码角色工具总数，不含私有源码、租约、令牌或 KProof。
- [ ] 已检查 Windows 兼容性，包括 POSIX 调用保护、只读文件清理及无 BOM UTF-8 JSON 输出。
