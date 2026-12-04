import { type ChatOpenAI } from "@langchain/openai";
import { watch, type UnwatchFn } from "@tauri-apps/plugin-fs";
import { DEFAULT_CONFIG_PATH } from "../paths";
import { ensureModelConfigFile, loadModelConfig, writeModelConfig } from "./loader";
import {
    fingerprintModelConfig,
    MIN_CONTEXT_WINDOW_TOKENS,
    ModelProfileSchema,
    ModelsConfigSchema,
    resolveActiveModelId,
    type ModelConfig,
    type ModelProfile,
    type ModelsConfig,
} from "./schema";
import { createChatModel } from "../model/factory";
import type { AgentReasoningEffort } from "../context";

export type ModelConfigListener = (next: ModelConfig, prev: ModelConfig) => void;

/** 用户主动切换模型时触发；与 onReload 区分：热重载和推理深度等参数调整不算切换。 */
export type ModelSelectListener = (next: ModelProfile, prev: ModelConfig) => void;

export interface ModelConfigManagerOptions {
    /** 文件变更防抖，避免编辑器连续写入触发多次重建 */
    debounceMs?: number;
}

let configFileQueue = Promise.resolve();

/** 各会话按顺序读写同一个文件，使新会话读到刚保存的选择。单次失败由调用方处理，队列继续运行。 */
function queueConfigFile<T>(operation: () => Promise<T>): Promise<T> {
    const task = configFileQueue.then(operation);
    configFileQueue = task.then(() => undefined, () => undefined);
    return task;
}

/**
 * 模型配置管理器。配置固定为 ~/.cache/keray_shell/model.json。
 *
 * 热重载思路：
 * 1. Graph 在 compile 时不绑定具体 ChatModel，节点每次 llmCall 都通过 getChatModel() 取实例
 * 2. 文件变更后异步重载配置，只失效模型缓存，图拓扑保持不变
 * 3. 进行中的 invoke 继续用旧实例；下一次节点执行自动切到新模型
 */
export class ModelConfigManager {
    /** 固定配置路径：~/.cache/keray_shell/model.json */
    readonly configPath = DEFAULT_CONFIG_PATH;
    private readonly debounceMs: number;
    /** 文件里的模型列表及新会话默认值。会话中的修改另外保存在 overrides 里。 */
    private configs: ModelsConfig;
    private readonly overrides = new Map<string, Partial<ModelConfig>>();
    private config: ModelProfile;
    private fingerprint: string;
    private model: ChatOpenAI | null = null;
    private unwatch: UnwatchFn | null = null;
    private readonly listeners = new Set<ModelConfigListener>();
    private readonly selectListeners = new Set<ModelSelectListener>();

    private constructor(configs: ModelsConfig, options: ModelConfigManagerOptions) {
        this.debounceMs = options.debounceMs ?? 200;
        this.configs = configs;
        const initialId = resolveActiveModelId(configs.models, configs.activeModelId);
        this.config = this.getSessionConfig(this.findModel(configs, initialId));
        this.fingerprint = this.createSelectedFingerprint(this.config);
    }

    /** Tauri 文件 API 为异步接口，管理器必须通过此工厂完成初始化。 */
    static async create(options: ModelConfigManagerOptions = {}): Promise<ModelConfigManager> {
        const configs = await queueConfigFile(async () => {
            await ensureModelConfigFile(DEFAULT_CONFIG_PATH);
            return loadModelConfig(DEFAULT_CONFIG_PATH);
        });
        return new ModelConfigManager(configs, options);
    }

    /**
     * 返回当前实际生效的模型配置，包含输入区已保存的推理深度和上下文预算。
     */
    getConfig(): ModelConfig {
        return this.config;
    }

    getSelectedModelId(): string {
        return this.config.id;
    }

    /** 返回完整模型列表，调用方不得直接修改返回值。 */
    getModelsConfig(): ModelsConfig {
        return this.configs;
    }

    /**
     * 切换本会话的模型，并保存界面上实际选中的模型与推理深度供新会话继承。
     */
    async selectModel(modelId: string, persist = true): Promise<boolean> {
        const prev = this.config;
        const next = this.getSessionConfig(this.findModel(this.configs, modelId));
        const changed = next.id !== prev.id;
        if (changed) {
            this.applyConfig(next);
            this.emitSelect(next, prev);
        }
        if (persist) await this.persistConfig(modelId, { reasoningEffort: next.reasoningEffort }, true);
        return changed;
    }

    /**
     * 更新当前模型的推理深度并写回 model.json。
     * reasoning 会进入 ChatOpenAI 构造参数，因此必须丢掉缓存实例。
     */
    async setReasoningEffort(value: AgentReasoningEffort, persist = true): Promise<ModelConfig> {
        return await this.updateConfig({ reasoningEffort: value }, persist);
    }

    /**
     * 更新当前模型送入模型的上下文预算并写回 model.json。
     * 该值只影响 llmCall 的历史裁剪；指纹变化时 applyConfigs 会决定是否重建 ChatModel。
     */
    async setContextWindowTokens(value: number, persist = true): Promise<ModelConfig> {
        const normalized = this.normalizeContextWindow(value, this.config.maxContextWindowTokens);
        if (this.config.contextWindowTokens === normalized) return this.config;
        return await this.updateConfig({ contextWindowTokens: normalized }, persist);
    }

    /** 返回当前 ChatModel。配置指纹没变就复用实例，变了才新建。 */
    getChatModel(): ChatOpenAI {
        if (!this.model) {
            this.model = createChatModel(this.getConfig());
        }
        return this.model;
    }

    /** 订阅热重载。返回取消订阅函数。 */
    onReload(listener: ModelConfigListener): () => void {
        this.listeners.add(listener);
        return () => {
            this.listeners.delete(listener);
        };
    }

    /** 订阅用户主动切换模型。返回取消订阅函数。 */
    onModelSelect(listener: ModelSelectListener): () => void {
        this.selectListeners.add(listener);
        return () => {
            this.selectListeners.delete(listener);
        };
    }

    /** 从磁盘重新加载。校验失败时保留上一份配置，避免把正在跑的 Agent 打挂。 */
    async reloadFromDisk(): Promise<boolean> {
        try {
            const next = await queueConfigFile(() => loadModelConfig(this.configPath));
            const selected = next.models.find((model) => model.id === this.config.id);
            // 默认值可能由其它会话写入。仅在本会话的模型被删除时，才回退到文件里的默认模型。
            const profile = selected ?? this.findModel(next, resolveActiveModelId(next.models, next.activeModelId));
            this.configs = next;
            return this.applyConfig(this.getSessionConfig(profile));
        } catch (error) {
            console.error("[langgraph-agent] 模型配置热重载失败，继续使用上一份配置:", error);
            return false;
        }
    }

    /**
     * 先校验本会话实际使用的配置，再记录改动字段。写盘时也只更新对应字段，
     * 避免将本会话临时调整的上下文预算带给新会话。
     */
    async updateConfig(partial: Partial<ModelConfig>, persist = false): Promise<ModelConfig> {
        const id = this.config.id;
        const next = ModelsConfigSchema.parse({
            ...this.configs,
            models: this.configs.models.map((model) => (model.id === id ? { ...this.config, ...partial } : model)),
        });
        const selected = this.findModel(next, id);
        this.overrides.set(id, { ...this.overrides.get(id), ...partial });
        this.applyConfig(selected);
        if (persist) await this.persistConfig(id, partial, partial.reasoningEffort !== undefined);
        return this.getConfig();
    }

    /** 监听 model.json；Tauri 插件在 Rust 侧完成防抖，再通知前端重载。 */
    async startWatch(): Promise<void> {
        if (this.unwatch) return;
        this.unwatch = await watch(
            this.configPath,
            () => {
                // watch 的回调不能等待 Promise，显式捕获异常避免未处理拒绝。
                void this.reloadFromDisk();
            },
            { delayMs: this.debounceMs },
        );
    }

    stopWatch(): void {
        this.unwatch?.();
        this.unwatch = null;
    }

    dispose(): void {
        this.stopWatch();
        this.listeners.clear();
        this.selectListeners.clear();
        this.model = null;
    }

    private applyConfig(next: ModelProfile): boolean {
        const prev = this.config;
        this.config = next;
        const fingerprint = this.createSelectedFingerprint(next);
        if (fingerprint === this.fingerprint) return false;
        this.fingerprint = fingerprint;
        this.model = null;
        this.emitReload(next, prev);
        return true;
    }

    /** 第一次用某个模型时记下该会话的推理深度，其余字段继续跟随设置页的热更新。 */
    private getSessionConfig(profile: ModelProfile): ModelProfile {
        const overrides = this.overrides.get(profile.id);
        if (!overrides) {
            this.overrides.set(profile.id, { reasoningEffort: profile.reasoningEffort });
            return profile;
        }
        const config = ModelProfileSchema.parse({ ...profile, ...overrides });
        // 设置页可能降低模型的最大上下文，此时收敛会话里的临时预算。
        config.contextWindowTokens = Math.min(config.contextWindowTokens, config.maxContextWindowTokens);
        return config;
    }

    /** 入队时记下目标模型，在队列里读取最新文件，避免旧会话把其它会话已保存的设置覆盖掉。 */
    private async persistConfig(id: string, partial: Partial<ModelConfig>, makeDefault: boolean): Promise<void> {
        await queueConfigFile(async () => {
            const current = await loadModelConfig(this.configPath);
            const profile = this.findModel(current, id);
            const next = ModelsConfigSchema.parse({
                activeModelId: makeDefault ? id : current.activeModelId,
                models: current.models.map((model) => (model.id === id ? { ...profile, ...partial } : model)),
            });
            if (JSON.stringify(next) !== JSON.stringify(current)) await writeModelConfig(this.configPath, next);
            this.configs = next;
        });
    }

    /** 滑动条和程序式调用都收敛到 1K 步进，并夹在模型声明的合法范围内。 */
    private normalizeContextWindow(value: number, maximum: number): number {
        return Math.min(maximum, Math.max(MIN_CONTEXT_WINDOW_TOKENS, Math.round(value / 1_000) * 1_000));
    }

    private findModel(configs: ModelsConfig, modelId: string): ModelProfile {
        const model = configs.models.find((item) => item.id === modelId);
        if (!model) throw new Error(`模型配置不存在: ${modelId}`);
        return model;
    }

    /** 模型 id 进入指纹，切换到参数完全相同的另一条配置时仍会触发重载事件。 */
    private createSelectedFingerprint(model: ModelProfile): string {
        return `${model.id}:${fingerprintModelConfig(model)}`;
    }

    private emitReload(next: ModelConfig, prev: ModelConfig) {
        for (const listener of this.listeners) listener(next, prev);
    }

    private emitSelect(next: ModelProfile, prev: ModelConfig) {
        for (const listener of this.selectListeners) listener(next, prev);
    }
}
