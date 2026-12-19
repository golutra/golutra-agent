# 任务生成与技能晋升

- `golutra-agent-evolution` 从 durable evaluation state 读取 GeneratedTask，计算 lexical novelty、difficulty、CapabilityFrontier 和 CurriculumItem；只有 fixture-only、no-external-side-effects 且位于配置难度区间的任务可被选择。
- OpenEndedBudget 限制生成数、选中数、每任务工具数和 wall-clock；越界计划被拒绝，不会无界探索。
- 每个选中任务在 `$GOLUTRA_AGENT_HOME/state/workspaces/<cwd-hash>/evolution-runs` 的隔离目录中启动独立 RuntimeHost，强制 deterministic mock provider、内置工具和无网络环境，不触碰用户主 workspace。
- run、plan、novelty、curriculum、environment recipe、frontier、execution 和 verification ref 持久化到 owner-only `evolution.json`，CLI/transport/TypeScript/Python SDK 可查询与驱动。
- SkillCandidate 必须经过 stage、regression-backed human review、checksum install，安装后只对匹配目标注入最多 3 条 context contributor，并支持 rollback。
- Evolution 不会自动修改 prompt、policy、provider route、runtime code 或主 workspace；网络探索、environment mutation 和自动二进制部署不在当前范围。

## 与当前 Runtime OS 的关系

当前 Runtime OS 已经提供：

```text
Runtime Event
State Projection
Context Projection
LoopDecision
VerificationRecord
PostTaskReview
ChangeManifest
Evaluation Harness
Artifact Store
Replay
```

当前 `golutra-agent-evolution` 已承载：

```text
Open-Endedness System
  Task Generator
  Curriculum Selector
  Novelty / Difficulty Scorer
  Capability Frontier Tracker
  Skill Extractor
  Benchmark Promoter
  Promotion Gate
```

它不绕过 runtime，不直接调用工具，不直接写 memory/policy。GeneratedTask 交给隔离 RuntimeHost 执行；Skill 只通过受治理 store 的 stage/review/install API 写入，并继续受 checksum、regression 和 rollback 约束。

## 完整链路

### 1. 输入来源

Open-Endedness 的任务来源不只来自用户输入，还包括：

- 历史失败
- near-miss benchmark
- 低覆盖能力区
- 真实项目变更
- 用户长期目标
- 工具能力缺口
- provider 失败模式
- memory 冲突

### 2. 生成候选任务

`Task Generator` 根据输入来源生成 `GeneratedTask`：

```text
GeneratedTask
  id
  source
  objective
  expected_learning_value
  novelty_hint
  difficulty_hint
  environment_recipe_ref
  budget_hint
  safety_constraints
```

### 3. 新颖性和难度评估

每个候选任务都要评估：

- 是否和已有任务重复
- 是否只是在刷已有 benchmark
- 是否太简单，没有学习价值
- 是否太难，当前能力无法推进
- 是否需要危险权限或真实外部副作用

### 4. 课程选择

`Curriculum Selector` 选择处在能力边界附近的任务：

```text
CurriculumItem
  generated_task_id
  novelty_score
  difficulty_score
  expected_learning_value
  selected_reason
  rejected_reason
```

### 5. 执行与验证

Open-Endedness System 不绕过 runtime，不直接调用工具，不直接写 skill/memory/policy。

执行链路必须仍然是：

```text
GeneratedTask
-> Runtime Loop
-> Tool / Provider / Policy
-> VerificationRecord
-> PostTaskReview
-> Evaluation Harness
```

### 6. 技能挖掘

成功 trajectory 可以生成 `SkillCandidate`：

```text
SkillCandidate
  source_trajectory
  reusable_pattern
  prerequisites
  steps
  evidence_refs
  failure_cases
  regression_refs
  promotion_status
```

技能不能因为模型说“可复用”就进入 skill library。必须通过：

- evidence check
- replay check
- regression check
- scope check
- rollback plan

### 7. Benchmark 晋升

失败、near-miss 和高价值边界任务可以晋升为 benchmark：

```text
BenchmarkPromotion
  source_failure
  fixture
  evaluator
  anti_overfit_notes
  accepted_by
```

benchmark 的价值不是记录一次失败，而是让未来系统更新能验证是否真的变好。

### 8. 演化改进

开放式系统最终产生的不是“自动修改一切”，而是候选改进：

```text
ChangeManifest
  target
  reason
  evidence
  expected_improvement
  regression_plan
  rollback_plan
```

候选改进必须经过 Promotion Gate 才能进入主系统。

## 新增数据模型

### OpenEndedRun

```text
OpenEndedRun
  id
  objective
  source_scope
  budget
  status
  generated_task_ids
  selected_task_ids
  promoted_skill_ids
  promoted_benchmark_ids
  blocked_reason
```

### GeneratedTask

```text
GeneratedTask
  id
  source
  objective
  novelty_score
  difficulty_score
  expected_learning_value
  environment_recipe
  safety_constraints
```

### CurriculumItem

```text
CurriculumItem
  task_id
  selected
  selected_reason
  rejected_reason
  frontier_ref
```

### NoveltyRecord

```text
NoveltyRecord
  task_id
  similar_tasks
  novelty_score
  duplicate_risk
  explanation
```

### CapabilityFrontier

```text
CapabilityFrontier
  mastered
  near_miss
  failed
  blocked
  missing_tools
  unstable_skills
```

### SkillCandidate

```text
SkillCandidate
  id
  source_trajectory
  reusable_pattern
  evidence_refs
  regression_refs
  scope
  promotion_status
```

### SkillPromotionRecord

```text
SkillPromotionRecord
  candidate_id
  reviewer
  regression_result
  rollback_plan
  promoted_at
```

### EnvironmentRecipe

```text
EnvironmentRecipe
  repo_ref
  fixture_refs
  dependency_snapshot
  permission_profile
  provider_profile
  replay_seed
```

### BenchmarkPromotion

```text
BenchmarkPromotion
  source_task_id
  failure_taxonomy
  fixture
  evaluator
  anti_overfit_notes
  accepted_by
```

## 指标体系

Open-Endedness 不能只看完成率。建议指标分五组。

### 能力增长

- mastered capability count
- near-miss 到 mastered 的转化率
- 新 skill 被复用次数
- benchmark 回归通过率

### 任务多样性

- GeneratedTask novelty score
- 任务来源覆盖度
- repo / tool / failure type 覆盖度

### 稳定性

- skill promotion 后 regression 失败率
- memory promotion 后冲突率
- compact 后恢复成功率

### 成本

- 每个 promoted skill 的 token 成本
- 每个 benchmark 的执行成本
- 开放式探索的无效任务比例

### 安全与治理

- 被 Safety Gate 拦截的任务数
- 需要 human review 的晋升比例
- 回滚次数

## 风险与门禁

Open-Endedness 最大风险是失控。必须设置门禁。

### Budget Gate

限制生成任务数、执行次数、token、工具调用和 wall-clock。

### Sandbox Gate

所有开放式任务先在 sandbox 或 fixture 中执行，默认不触碰真实 workspace。

### Novelty Gate

重复任务不进入课程队列，避免系统刷熟题。

### Safety Gate

危险命令、网络外发、凭据访问、真实发布和破坏性写入必须默认拒绝或人工确认。

### Promotion Gate

候选 skill、memory、policy、benchmark 必须有 evidence、verification、regression 和 rollback。

### Human Review Gate

影响全局规则、权限、provider routing、长期 memory 的变更必须人工确认。

## 与主架构的连接点

```text
Open-Endedness System
  -> Runtime Loop
  -> Evaluation Harness
  -> Memory Governance
  -> Skill System
  -> Policy System
  -> Benchmark Store
  -> ChangeManifest
  -> ImprovementCandidate
  -> RegressionResult
  -> PromotionDecision
```

Open-Endedness System 不直接拥有执行能力，而是调用：

- `golutra-agent-runtime` 执行任务
- `golutra-agent-verify` 验证结果
- `golutra-agent-eval` 做 replay 和 benchmark
- `golutra-agent-memory` 管理 memory 晋升
- `golutra-agent-policy` 管理策略晋升
- `golutra-agent-store` 保存 event、artifact、fixture
- `agent-improvement-loop` 管理候选改进、回归结果和晋升决策

### Promotion Gate 与主系统隔离

Open-Endedness 生成的任务、技能、memory、policy 和 provider routing 建议都先作为候选项存在，不能直接写入主系统。

推荐隔离链路：

```text
candidate
-> sandbox run
-> novelty / difficulty
-> verification
-> regression
-> human review
-> promotion
```

运行时代码候选与发布由[独立控制面](self-evolving-runtime-design.md)管理。
