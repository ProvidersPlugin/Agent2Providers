<!--
提交前请先阅读仓库内的提 PR 指南：.agents/skills/pr-guide/SKILL.md
Before opening a PR, please read .agents/skills/pr-guide/SKILL.md.
注意：本仓库已关闭 Issues，问题讨论请前往 aimod-cc/Agent2API Issues；PR 目标分支必须选 beta。
-->

## 改动说明 / Summary

<!-- 说明涉及哪个提供商插件（wasm/<id>）、解决了什么问题及核心实现 -->
- 目标插件 / Target plugin:

## 关联主程序 Issue / Related Main Repo Issue

<!-- 如有对应的主程序 Issue 请填写完整链接或 aimod-cc/Agent2API#编号 -->
- Related:

## 验证情况 / Verification

- [ ] 已通过 WASM 编译检查（`cargo check --manifest-path wasm/Cargo.toml --workspace --target wasm32-unknown-unknown`）
- [ ] 已运行并补充相关单元测试（含正向与边界/异常用例）
- [ ] 真实账号实测状态（请二选一如实勾选）：
  - [ ] 已使用真实账号完成实测
  - [ ] 仅完成编译与单元测试，尚未进行真实账号实测

验证说明：

## 提交前自查 / Pre-Submission Checklist

- [ ] 本 PR 目标分支（base）为 **`beta`**（非 `main`）
- [ ] 只聚焦单一目标插件/问题，未顺手改动无关插件，且**未修改任何版本号**
- [ ] 严守 WASM 沙箱与最小权限原则，未泄露令牌/Cookie 等敏感信息，未伪造用量或成功状态
- [ ] Commit 记录中不包含 AI 的 `Co-Authored-By` trailer
- [ ] 我已亲自审阅全部 diff 并对本次提交负责（如正文由 AI 生成或代笔，已在末尾单独一行附注固定落款）
