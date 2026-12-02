---
name: github-releases
description: 示例自定义抓取组件：获取 GitHub 仓库的最新发布版本与更新日志。
---

# GitHub Releases 抓取组件（`custom:github-releases`）

演示如何编写一个 Skill 式自定义抓取组件：
- 声明 `component.json` 参数表，设置页 UI 自动渲染输入框；
- 通过 `stdin` 接收 `{ target, params }` JSON；
- 向 `stdout` 输出 `{ statusCode, finalUrl, contentType, body, items }` JSON，可直接返回标准化 `items` 数组，也可交由下游 Processor 继续过滤或格式化。
