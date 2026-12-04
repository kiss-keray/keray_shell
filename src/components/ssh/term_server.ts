import { Channel } from "@tauri-apps/api/core";
import { FitAddon } from "@xterm/addon-fit";
import type { IBufferRange, ITerminalInitOnlyOptions, ITerminalOptions } from "@xterm/xterm";
import { Terminal } from "@xterm/xterm";
import type { ISearchOptions } from "@xterm/addon-search";
import { SearchAddon } from "@xterm/addon-search";
import { invoke } from "../../utils/project";
import type { ChannelInstance } from "../../stores/channelInstances";
import { SerializeAddon } from "@xterm/addon-serialize";
import { resolveRemoteHome } from "@/utils/fsUtil";
import { normalizePosixPath, parseOsc7Cwd, terminalDataToString } from "@/utils/termCwd";
const searchOptions: ISearchOptions = {
    decorations: {
        matchOverviewRuler: "yellow",
        activeMatchColorOverviewRuler: "blue",
        matchBackground: "yellow",
        activeMatchBackground: "blue",
    },
};

export type TermConfig = {
    fontFamily: string;
    fontSize: number;
    lineHeight: number;
    scrollback: number;
    letterSpacing: number;
    allowProposedApi: boolean;
};

/** 与 Pinia 中终端偏好同步，供新建终端与设置弹窗使用 */
export interface TerminalSnapshot {
    options: ITerminalOptions & ITerminalInitOnlyOptions;
    buffer: string;
    select?: IBufferRange;
    offsety: number;
}
type TerminalReader = Channel<string | Uint8Array<ArrayBufferLike>>;

// Agent 按标签页的 sessionId 查找终端，连接中断时保留这条映射。
const SESSION_MAP = new Map<string, TermServer>();
export default class TermServer {
    private readonly server: ChannelInstance;
    private fitAddon: FitAddon;
    private searchAddon: SearchAddon;
    private serializeAddon: SerializeAddon;
    private terminal: Terminal | null = null;
    private reader?: TerminalReader;
    private canAutoReconnect = false;
    private pingTask: ReturnType<typeof setTimeout> | undefined;
    private zeroLineNumber: number = 0;
    private currentCwd = "/";
    private homeDir = "/";
    private selectedText: string | null = null;

    private lineNumberChangeFun: VoidFunction = () => {};
    private keyEventFun: KeyEventCallback = () => false;
    private cwdChangeCallback: ((path: string) => void) | null = null;
    private onDataCallback: ((data: string) => void) | null = null;
    private onSearchChangeCallback: ((count: number, index: number) => void) | null = null;

    public lineCount: number = 0;

    public lineData: string[] = [];

    //
    private _lastChangeFontSizeTime: number = 0;

    private termConfig: TermConfig = {
        fontFamily: DEFAULT_FONT_FAMILY,
        fontSize: 12,
        letterSpacing: 0,
        lineHeight: 1.2,
        allowProposedApi: true,
        scrollback: 0,
    };
    private pty_config = {
        term: "xterm-256color",
        col_width: 120,
        row_height: 80,
        pix_width: 0,
        pix_height: 0,
    };

    constructor({ server }: { server: ChannelInstance }) {
        this.server = server;
        this.fitAddon = new FitAddon();
        this.searchAddon = new SearchAddon();
        this.serializeAddon = new SerializeAddon();
        SESSION_MAP.set(this.server.sessionId, this);
    }

    public static getTermServer(sessionId: string): TermServer | undefined {
        return SESSION_MAP.get(sessionId);
    }

    _ps(): {
        serverId: string;
        sid: string;
    } {
        return {
            serverId: this.server.server.id,
            sid: this.server.sessionId,
        };
    }

    _active(): boolean {
        return this.server.status === "connected";
    }

    private _ping(reader: TerminalReader) {
        this.pingTask = setTimeout(async () => {
            if (this.reader !== reader) return;
            try {
                await invoke("ping", this._ps());
            } catch {
                this.onDisconnect(reader);
                return;
            }
            if (this.reader !== reader) return;
            // 自动重连后等一次心跳通过，再允许下一次自动重连，避免连续断线时循环重试。
            this.canAutoReconnect = true;
            this._ping(reader);
        }, 10000); // 10秒ping一次
    }

    _fit() {
        this.fitAddon.fit();
        this.pty_config.col_width = this.terminal!.cols;
        this.pty_config.row_height = this.terminal!.rows;
    }

    settingConfig(p: Partial<TermConfig>): void {
        if (p.fontFamily !== undefined) this.termConfig.fontFamily = p.fontFamily;
        if (p.fontSize !== undefined) this.termConfig.fontSize = Math.max(8, Math.min(32, p.fontSize));
        if (p.lineHeight !== undefined) this.termConfig.lineHeight = Math.max(1, Math.min(2, p.lineHeight));
        if (p.scrollback !== undefined) this.termConfig.scrollback = Math.max(100, Math.min(100000, p.scrollback));
        if (!this.terminal) return;
        const t = this.terminal;
        t.options.fontSize = this.termConfig.fontSize;
        t.options.lineHeight = this.termConfig.lineHeight;
        t.options.fontFamily = this.termConfig.fontFamily;
        t.options.scrollback = this.termConfig.scrollback;
        this._fit();
    }

    initTerminal(dom: HTMLElement, options?: ITerminalOptions & ITerminalInitOnlyOptions) {
        const terminal = new Terminal({
            ...this.termConfig,
            ...options,
            // 用户查看过历史输出后，键盘输入需要回到缓冲区底部；否则 Vim 的“:”命令行
            // 仍绘制在实际最后一行，但 xterm 视口停留在上方，看起来像命令行超出显示区域。
            scrollOnUserInput: false,
            convertEol: true,
            documentOverride: dom,
            macOptionIsMeta: true,
            reflowCursorLine: true,
            scrollOnEraseInDisplay: true,
        });
        this.terminal = terminal;
        terminal.loadAddon(this.fitAddon);
        terminal.loadAddon(this.searchAddon);
        terminal.loadAddon(this.serializeAddon);
        terminal.open(dom);
        terminal.onData(this._onData.bind(this));
        terminal.onKey(({ domEvent }) => {
            // 连接断开时，按键可以手动重连当前标签页。
            if (this.server.status === "disconnected") {
                void this.connect();
                return;
            }
            if (this.keyEventFun(domEvent)) {
                domEvent.stopPropagation();
                domEvent.preventDefault();
            }
        });
        this._fit();
        this.pty_config.col_width = terminal.cols;
        this.pty_config.row_height = terminal.rows;
        {
            const fit = () => {
                this._fit();
                if (this._active()) {
                    invoke("resize_pty", {
                        ...this._ps(),
                        pty: this.pty_config,
                    });
                }
            };
            let last_time = 0;
            let resizeEndTimer: ReturnType<typeof setTimeout> | undefined;
            // 当容器尺寸变化时重新 fit
            const observer = new ResizeObserver(() => {
                // 每一帧来时都要清除上一次的定时器
                clearTimeout(resizeEndTimer);
                const now = new Date().getTime();
                // resize/布局动画过程中保留节流 fit，避免每一帧都触发终端重排。
                if (now - last_time > 50) {
                    last_time = now;
                    // 当前帧已经fit了就不管
                    return fit();
                }
                // 节流可能跳过最后一帧：容器已变为最终高度，但 xterm 仍停留在中间高度，
                // 此时底部内容会被父容器的 overflow:hidden 裁掉。尺寸稳定后必须补一次最终 fit，
                // 并在 fit 之后把最终行列数同步给 PTY，保证前后端使用同一套尺寸。
                resizeEndTimer = setTimeout(() => {
                    return fit();
                }, 100);
            });
            observer.observe(dom);
        }
        this.bindSearchAddon();
    }

    public async connect(noSnapshot = true, automatic = false): Promise<void> {
        // reader 同时标记连接中的请求，避免手动和自动重连并发打开同一通道。
        if (this.reader || SESSION_MAP.get(this.server.sessionId) !== this) return;
        const readerChannel = new Channel<string | Uint8Array<ArrayBufferLike>>();
        this.reader = readerChannel;
        this.canAutoReconnect = !automatic;
        this.server.status = "connecting";
        if (noSnapshot) this.terminal!.write("连接中...\r\n");
        readerChannel.onmessage = (message) => {
            if (this.reader !== readerChannel) return;
            if (message.length === 1 && message[0] === 0) {
                this.onDisconnect(readerChannel);
                return;
            }
            this.terminal!.write(message);
            const text = terminalDataToString(message);
            for (const path of parseOsc7Cwd(text, this.homeDir)) {
                this._setCwd(path);
            }
        };
        await invoke("open_ssh", {
            ...this._ps(),
            reader: readerChannel,
            pty: this.pty_config,
        })
            .then(async () => {
                if (this.reader !== readerChannel) return;
                this._ping(readerChannel);
                this.server.status = "connected";
                const home = await resolveRemoteHome(this.server.server.id).catch(() => "/");
                if (this.reader !== readerChannel) return;
                this.homeDir = normalizePosixPath(home);
                this.currentCwd = this.homeDir;
            })
            .catch(() => {
                if (this.reader !== readerChannel) return;
                this.reader = undefined;
                this.server.status = "disconnected";
                if (noSnapshot) this.terminal!.write("连接失败\r\n");
            });
    }

    private onDisconnect(reader: TerminalReader) {
        // 心跳、写入和输出通道可能同时报告断线，只处理当前通道的第一次通知。
        if (this.reader !== reader) return;
        const reconnect = this._active() && this.canAutoReconnect;
        this.reader = undefined;
        clearTimeout(this.pingTask);
        this.server.status = "disconnected";
        this.terminal!.write("连接断开\r\n");
        if (reconnect) void this.connect(true, true);
    }

    close() {
        // 关闭或移走标签页才清理登记，已排队的旧通道消息会被忽略。
        this.reader = undefined;
        clearTimeout(this.pingTask);
        if (SESSION_MAP.get(this.server.sessionId) === this) SESSION_MAP.delete(this.server.sessionId);
    }

    resetSearch() {
        // 清空后如果搜索打开的 重置搜索
        this.clearDecorations();
        this.searchAddon.dispose();
        this.searchAddon = new SearchAddon();
        this.terminal!.loadAddon(this.searchAddon);
        this.bindSearchAddon();
    }

    clearSelection() {
        this.terminal!.clearSelection();
    }

    clearDecorations() {
        // findNext("")才会清除搜索结果
        this.searchAddon.findNext("");
    }

    clear() {
        this.terminal!.clear();
    }

    selectLines(start: number, end: number) {
        this.terminal!.selectLines(start, end);
    }

    findNext(term: string, options?: ISearchOptions) {
        this.searchAddon.findNext(term, {
            ...searchOptions,
            ...options,
        });
    }

    findPrevious(term: string, options?: ISearchOptions) {
        this.searchAddon.findPrevious(term, {
            ...searchOptions,
            ...options,
        });
    }

    async write(cmd: string) {
        this.sendInput(cmd);
        this.foucus();
    }

    private sendInput(cmd: string) {
        const reader = this.reader;
        if (!reader || !this._active()) return;
        // 写入失败只尝试恢复连接，保留原命令未知的执行状态。
        void invoke("write_cmd", { ...this._ps(), cmd }).catch(() => this.onDisconnect(reader));
    }

    changeFontSize(add: number): number | null {
        const sizex = this.terminal!.options.fontSize!;
        // 默认10px
        if (add === 0) add = 10 - sizex;
        const size = Math.max(8, Math.min(32, sizex + add));
        // 间隔60毫秒调一次  避免过于频繁
        const now = new Date().getTime();
        if (now - this._lastChangeFontSizeTime < 60) return null;
        this._lastChangeFontSizeTime = now;
        this.terminal!.options.fontSize = size;
        this._fit();
        return size;
    }

    // 手动降某一行设置为原点
    settingZeroLine(lineNunber: number) {
        this.zeroLineNumber = this.zeroLineNumber === lineNunber ? 0 : lineNunber;
        this.lineNumberChangeFun();
    }

    foucus() {
        this.terminal!.focus();
    }

    snapshot(): TerminalSnapshot {
        const terminal = this.terminal!;
        return {
            options: terminal.options,
            buffer: this.serializeAddon.serialize(), // 终端缓存
            select: terminal.getSelectionPosition(), // 当前选中的位置
            offsety: terminal.buffer.active.viewportY, // 获取首行位置
        };
    }

    snapshotReset(snapshot: TerminalSnapshot, dom: HTMLElement) {
        this.initTerminal(dom, snapshot.options);
        const terminal = this.terminal!;
        terminal.write(snapshot.buffer, () => {
            terminal.scrollToLine(snapshot.offsety);
            if (snapshot.select) {
                const { start: s, end: e } = snapshot.select;
                let start = s;
                if (s.y === e.y && s.x > e.x) start = e;
                else if (s.y > e.y) start = e;
                const end = start === e ? s : e;
                if (s.y === e.y) {
                    terminal.select(start.x, start.y, end.x - start.x);
                } else {
                    const cols = terminal.cols;
                    const len = (end.y - start.y - 1) * cols + (cols - start.x) + end.x;
                    terminal.select(start.x, start.y, len);
                }
            }
        });
        // 快照恢复的写入内容后重新fit一次并通知后端
        setTimeout(() => {
            this._fit();
            invoke("resize_pty", {
                ...this._ps(),
                pty: this.pty_config,
            });
        }, 50);
    }

    public _onData(data: string) {
        this.lineNumberChangeFun();
        // 如果是ctrl+c 并且有选择文本 不处理
        if (data === "\u0003" && this.selectedText) {
            return;
        }
        if (!this._active()) return;
        this.onDataCallback?.(data);
        this.sendInput(data);
    }

    private _setCwd(path: string) {
        const normalized = normalizePosixPath(path);
        if (normalized === this.currentCwd) return;
        this.currentCwd = normalized;
        this.cwdChangeCallback?.(normalized);
    }

    // 监听
    onLineNumberChange(calll: (p: { nums: Array<[number, number]>; height: number; fontSize: number }) => void) {
        this.lineNumberChangeFun = () => {
            // @ts-ignore
            window.terminal = this.terminal;
            // @ts-ignore
            const lineHeight = this.terminal._core._renderService.dimensions.css.cell.height;
            const activeNums = this.pty_config.row_height;
            let sn = this.terminal!.buffer.active.viewportY + 1;
            const zero = this.zeroLineNumber;
            sn = sn - zero;
            const nums: Array<[number, number]> = [];
            for (let i = 0; i < activeNums; i++) {
                nums.push([Math.abs(sn + i), sn + zero + i]);
            }
            {
                const buffer = this.terminal!.buffer.active;
                const lines: string[] = [];
                let current = "";
                for (let i = 0; i < buffer.length; i++) {
                    const line = buffer.getLine(i);
                    if (!line) continue;
                    const text = line.translateToString(true);
                    if (line.isWrapped) {
                        current += text;
                    } else {
                        if (current) lines.push(current);
                        current = text;
                    }
                }
                if (current) lines.push(current);
                this.lineData = lines;
            }
            this.lineCount = this.lineData.length;
            calll({
                nums,
                height: lineHeight,
                fontSize: Math.min(14, this.termConfig.fontSize * 0.7),
            });
        };
        this.terminal!.onResize(this.lineNumberChangeFun);
        this.terminal!.onRender(this.lineNumberChangeFun);
    }

    onSelectionChange(selectionChangeFun: (text: string) => void) {
        this.terminal!.onSelectionChange(() => {
            const text = this.terminal!.getSelection();
            // 延迟赋值到this
            setTimeout(() => {
                this.selectedText = text;
            }, 60);
            selectionChangeFun(text);
        });
    }

    onSearchChange(call: (count: number, index: number) => void) {
        this.onSearchChangeCallback = call;
    }

    onKeyEvent(call: KeyEventCallback) {
        this.keyEventFun = call;
    }

    onCwdChange(call: (path: string) => void) {
        this.cwdChangeCallback = call;
    }

    onData(call: (data: string) => void) {
        this.onDataCallback = call;
    }

    private bindSearchAddon() {
        this.searchAddon.onDidChangeResults(({ resultCount, resultIndex }) => {
            this.onSearchChangeCallback?.(resultCount, resultIndex);
        });
    }
}
