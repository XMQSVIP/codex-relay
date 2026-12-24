# ModelTrace v6

[上游仓库](https://github.com/xqy2006/ModelTrace) 采用 [MIT 许可](LICENSE)，对应提交记录在 `revision` 中。`challenge-browser.js` 和 `fingerprint-core.js` 来自上游 `static/`，`gpt_bank.json` 来自 `data/`。这些文件随服务内置，供首次运行和回退时使用。运行中的服务可[自动更新](../../../docs/ACCOUNT-MANAGEMENT.md#modeltrace-更新)，无需修改源码。维护内置副本可使用[同步脚本](../../../scripts/update_modeltrace.py)。

`reference.json` 取自上游提交 `9dfc8ae9e6a162b5a7f27e088bf7db7e2ecca6ab` 的 `data/gpt_reference.jsonl` 前三条 GPT-5.4 记录，仅保留回答文本及要求的数字数量，作为固定的离线回归样本。同步时保持样本不变，便于验证新版本。
