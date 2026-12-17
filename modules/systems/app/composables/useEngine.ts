import { invoke } from '@tauri-apps/api/core'
import type {
  AppSettings,
  BacktestResult,
  CacheStats,
  EngineStatus,
  Fund,
  FundResult,
  LiveResult,
  RankingArchiveStatus,
  RunConfig,
  SystemMeta,
} from '#systems/types'

export function isTauri(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window
}

let engineQueue: Promise<unknown> = Promise.resolve()

/**
 * Run an evaluation with the engine all to itself.
 *
 * The Python sidecar answers one request at a time and its `eval:progress`
 * notifications carry no job id, so overlapping runs cannot be told apart —
 * whoever routes the events would paint one job's ticks onto the other's bar.
 * Chaining every run through here keeps exactly one job in flight.
 */
export function runExclusive<T>(job: () => Promise<T>): Promise<T> {
  const next = engineQueue.then(job, job)
  engineQueue = next.catch(() => undefined)
  return next
}

/**
 * Thin typed wrappers around the Rust `invoke()` commands. Everything that
 * touches the Python engine flows through here.
 */
export function useEngine() {
  return {
    isTauri,

    // Systems & settings
    listSystems: () => invoke<SystemMeta[]>('plugin:systems|list_systems'),
    createSystem: (name: string, short: string, description: string, config?: RunConfig, icon?: string) =>
      invoke<SystemMeta>('plugin:systems|create_system', { name, short, description, config, icon }),
    deleteSystem: (systemId: string) => invoke<void>('plugin:systems|delete_system', { systemId }),
    getSystemConfig: (systemId: string) => invoke<RunConfig>('plugin:systems|get_system_config', { systemId }),
    saveSystemConfig: (systemId: string, config: RunConfig, metadata?: SystemMeta) =>
      invoke<RunConfig>('plugin:systems|save_system_config', { systemId, config, metadata }),
    getAppSettings: () => invoke<AppSettings>('plugin:systems|get_app_settings'),
    updateAppSettings: (settings: AppSettings) =>
      invoke<AppSettings>('plugin:systems|update_app_settings', { settings }),

    // Engine lifecycle
    startEngine: () => invoke<EngineStatus>('plugin:systems|start_engine'),
    stopEngine: () => invoke<EngineStatus>('plugin:systems|stop_engine'),
    engineStatus: () => invoke<EngineStatus>('plugin:systems|engine_status'),

    // Evaluation
    pairMarkets: (exchange: string) => runExclusive(() =>
      invoke<{ exchange: string; exchanges: string[]; pairs: string[] }>('plugin:systems|pair_markets', { exchange })),
    liveEval: (systemId: string, config: RunConfig) =>
      invoke<LiveResult>('plugin:systems|live_eval', { systemId, config, full: true }),
    runBacktest: (systemId: string, config: RunConfig) =>
      invoke<BacktestResult>('plugin:systems|run_backtest', { systemId, config, full: true }),

    // Funds
    listFunds: () => invoke<Fund[]>('plugin:systems|list_funds'),
    /** `parentId`: save it as a sub-fund of that fund too, in one step. */
    saveFund: (fund: Fund, parentId?: string) => invoke<Fund>('plugin:systems|save_fund', { fund, parentId: parentId ?? null }),
    deleteFund: (fundId: string) => invoke<void>('plugin:systems|delete_fund', { fundId }),
    runFund: (fundId: string, live: boolean) => invoke<FundResult>('plugin:systems|run_fund', { fundId, live, full: true }),

    // Cache
    cacheStats: () => invoke<CacheStats>('plugin:systems|cache_stats'),
    clearCache: (scope: 'rankings' | 'ohlcv' | 'all') =>
      invoke<{ ok: boolean; scope: string }>('plugin:systems|clear_cache', { scope }),
    // Queued like an evaluation: the engine answers one request at a time,
    // and a quick call stuck behind a long backtest would time out.
    rankingArchive: (action: 'status' | 'build' | 'cancel') => runExclusive(() =>
      invoke<RankingArchiveStatus>('plugin:systems|ranking_archive', { action })),
  }
}
