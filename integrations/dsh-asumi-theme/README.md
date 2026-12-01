# dsh-asumi-theme

面向 **DeepSeek Harness Uncensored (DSHU)** 与官方 **DeepSeek Harness (DSH)** 的「**錦 あすみ**」冬雪主题插件，设计结构参考 [dsh-luna-theme](https://github.com/shinku-xuan/dsh-luna-theme)，与独立桌宠 **Asumi Desktop** 深度融合。

## 视觉与联动特性

- **冬雪・白藤双模式配色**：
  - **深色模式（雪夜電脳）**：深邃靛蓝兜帽底色（`#11172c`）+ 冰蓝发色主强调（`#8ab4f8`）+ 薄荷翡翠眼瞳链接色（`#7ee8d4`）+ 冰霜毛玻璃菜单。
  - **浅色模式（白藤雪晴）**：雪白与淡白藤紫玻璃层 + 靛蓝主色（`#4a5cc4`）+ 深翠绿链接（`#0f766e`），所有文本均符合可读对比度。
- **原创程序化雪景背景动画**：
  - 60fps 轻量 Canvas 飘雪（含六角雪花结晶 + 柔光微粒，贴合あすみ雪花发饰意象）+ 缓慢呼吸的冰蓝/薄荷极光氛围层；切到后台或开启减少动态效果时自动暂停，零额外 CPU 占用。
- **与 Asumi Desktop 实时联动**：
  - 右下角半透雪花状态胶囊（`❄ あすみ在线`），通过 Host 侧本地代理检测 `127.0.0.1:3099/health`，点开可随时开关飘雪/极光、调节背景浓度，或一键切换桌宠表情与存在方式。
  - **思考表情自动同步**：模型推理生成时自动向 Asumi Desktop 发送 `pet-state: serious`，回复完成后切回 `default`。
- **零外部依赖、高抗升级能力**：
  - 客户端无任何 React / DSH 内部包依赖；Host 端仅使用可选 `webServer` 注入，即使 DSH/DSHU 升级也不会阻塞启动。

## 安装

运行仓库根目录的一键脚本（已集成主题插件安装）：

```bash
pnpm setup:dsh
```

若想临时停用主题，在 `~/.dsh-uncensored/profiles/desktop/cordis.patch.yml` 中加入：

```yaml
- id: dsh-asumi-theme
  disabled: true
```
