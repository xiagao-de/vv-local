import React, { useEffect, useId } from 'react';
import { X, Monitor, Laptop, Terminal } from 'lucide-react';
import { startWindowDrag, zoomWindow } from '../types';

export function DragRegion({
  className = '',
  children,
}: {
  className?: string;
  children?: React.ReactNode;
}) {
  return (
    <div
      className={className}
      onMouseDown={(e) => {
        if (e.button !== 0) return;
        const target = e.target as HTMLElement;
        if (target.closest('button, input, textarea, select, a, [data-no-drag]')) return;
        startWindowDrag();
      }}
      onDoubleClick={(e) => {
        const target = e.target as HTMLElement;
        if (target.closest('button, input, textarea, select, a, [data-no-drag]')) return;
        zoomWindow();
      }}
    >
      {children}
    </div>
  );
}

export function Switch({
  checked,
  onChange,
  disabled = false,
  accent = 'indigo',
  size = 'md',
}: {
  checked: boolean;
  onChange: (next: boolean) => void;
  disabled?: boolean;
  accent?: 'indigo' | 'emerald';
  size?: 'sm' | 'md';
}) {
  const trackOn =
    accent === 'emerald'
      ? 'bg-emerald-500 shadow-[0_0_16px_rgba(16,185,129,0.45)]'
      : 'bg-indigo-500 shadow-[0_0_14px_rgba(99,102,241,0.4)]';
  const trackSize = size === 'sm' ? 'h-5 w-9' : 'h-6 w-11';
  const thumbSize = size === 'sm' ? 'h-3.5 w-3.5' : 'h-4.5 w-4.5';
  const translate =
    size === 'sm'
      ? checked
        ? 'translate-x-4.5'
        : 'translate-x-0.5'
      : checked
        ? 'translate-x-5.5'
        : 'translate-x-0.5';

  return (
    <button
      type="button"
      role="switch"
      aria-checked={checked}
      disabled={disabled}
      onClick={() => onChange(!checked)}
      className={`relative inline-flex shrink-0 items-center rounded-full border border-white/10 transition-all duration-200 focus:outline-none ${trackSize} ${
        checked ? trackOn : 'bg-white/[0.08] hover:bg-white/[0.12]'
      } ${disabled ? 'opacity-45 cursor-not-allowed' : 'cursor-pointer'}`}
    >
      <span
        className={`inline-block rounded-full bg-white shadow-sm transition-transform duration-200 ease-out ${thumbSize} ${translate}`}
      />
    </button>
  );
}

export function SegmentedControl<T extends string>({
  value,
  onChange,
  options,
  size = 'md',
}: {
  value: T;
  onChange: (next: T) => void;
  options: Array<{ value: T; label: string; count?: number }>;
  size?: 'sm' | 'md';
}) {
  return (
    <div className="inline-flex items-center gap-0.5 rounded-xl bg-white/[0.04] p-1 border border-white/[0.07]">
      {options.map((opt) => {
        const active = opt.value === value;
        return (
          <button
            key={opt.value}
            type="button"
            onClick={() => onChange(opt.value)}
            className={`relative inline-flex items-center gap-1.5 rounded-lg font-medium transition-all cursor-pointer ${
              size === 'sm' ? 'px-2.5 py-1 text-xs' : 'px-3 py-1.5 text-[12.5px]'
            } ${
              active
                ? 'bg-white/[0.11] text-white shadow-[inset_0_1px_0_rgba(255,255,255,0.12),0_1px_3px_rgba(0,0,0,0.3)]'
                : 'text-zinc-400 hover:text-zinc-200 hover:bg-white/[0.03]'
            }`}
          >
            <span>{opt.label}</span>
            {opt.count !== undefined && (
              <span
                className={`font-mono-num text-[10.5px] px-1.5 py-0.2 rounded-full ${
                  active ? 'bg-indigo-500/25 text-indigo-200' : 'bg-white/[0.06] text-zinc-500'
                }`}
              >
                {opt.count}
              </span>
            )}
          </button>
        );
      })}
    </div>
  );
}

export function StatusDot({
  tone,
  pulse = false,
}: {
  tone: 'emerald' | 'amber' | 'rose' | 'indigo' | 'zinc';
  pulse?: boolean;
}) {
  const colorMap = {
    emerald: 'bg-emerald-400 shadow-[0_0_8px_rgba(52,211,153,0.75)]',
    amber: 'bg-amber-400 shadow-[0_0_8px_rgba(251,191,36,0.7)]',
    rose: 'bg-rose-400 shadow-[0_0_8px_rgba(251,113,133,0.7)]',
    indigo: 'bg-indigo-400 shadow-[0_0_8px_rgba(129,140,248,0.75)]',
    zinc: 'bg-zinc-600',
  };
  const ringMap = {
    emerald: 'bg-emerald-400',
    amber: 'bg-amber-400',
    rose: 'bg-rose-400',
    indigo: 'bg-indigo-400',
    zinc: 'bg-zinc-500',
  };
  return (
    <span className="relative inline-flex h-2 w-2 shrink-0">
      {pulse && (
        <span
          className={`absolute inline-flex h-full w-full rounded-full opacity-55 animate-ping ${ringMap[tone]}`}
        />
      )}
      <span className={`relative inline-flex h-2 w-2 rounded-full ${colorMap[tone]}`} />
    </span>
  );
}

export function PlatformBadge({
  platform,
  online = true,
}: {
  platform: string;
  online?: boolean;
}) {
  const p = platform.toLowerCase();
  const isWin = p.includes('win');
  const isMac = p.includes('mac') || p.includes('darwin');
  const isLinux = p.includes('linux');

  const tone = !online
    ? 'bg-white/[0.04] border-white/[0.07] text-zinc-500'
    : isWin
      ? 'bg-sky-500/12 border-sky-400/25 text-sky-300'
      : isMac
        ? 'bg-indigo-500/14 border-indigo-400/25 text-indigo-300'
        : isLinux
          ? 'bg-amber-500/12 border-amber-400/25 text-amber-300'
          : 'bg-white/[0.06] border-white/[0.1] text-zinc-300';

  return (
    <div
      className={`flex h-10 w-10 shrink-0 items-center justify-center rounded-xl border ${tone}`}
    >
      {isWin ? (
        <svg className="h-4.5 w-4.5" viewBox="0 0 24 24" fill="currentColor">
          <path d="M3 5.5L10.5 4.4V11.5H3V5.5ZM11.7 4.2L21 3V11.5H11.7V4.2ZM3 12.7H10.5V19.8L3 18.7V12.7ZM11.7 12.7H21V21L11.7 19.7V12.7Z" />
        </svg>
      ) : isMac ? (
        <Laptop className="h-4.5 w-4.5" />
      ) : isLinux ? (
        <Terminal className="h-4.5 w-4.5" />
      ) : (
        <Monitor className="h-4.5 w-4.5" />
      )}
    </div>
  );
}

export function Modal({
  open,
  onClose,
  title,
  subtitle,
  widthClass = 'max-w-md',
  children,
}: {
  open: boolean;
  onClose: () => void;
  title: string;
  subtitle?: string;
  widthClass?: string;
  children: React.ReactNode;
}) {
  useEffect(() => {
    if (!open) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [open, onClose]);

  if (!open) return null;
  return (
    <div
      className="fixed inset-0 z-50 flex items-center justify-center bg-black/68 backdrop-blur-md p-4"
      onMouseDown={(e) => {
        if (e.target === e.currentTarget) onClose();
      }}
    >
      <div
        className={`animate-modal-in w-full ${widthClass} rounded-2xl border border-white/[0.11] bg-[#12141E]/96 shadow-[0_24px_80px_rgba(0,0,0,0.75),inset_0_1px_0_rgba(255,255,255,0.08)] overflow-hidden`}
      >
        <div className="flex items-start justify-between gap-3 border-b border-white/[0.06] px-5 py-4">
          <div>
            <h3 className="text-[15px] font-semibold tracking-[-0.01em] text-white">{title}</h3>
            {subtitle && <p className="mt-0.5 text-xs text-zinc-400">{subtitle}</p>}
          </div>
          <button
            type="button"
            onClick={onClose}
            className="rounded-lg p-1.5 text-zinc-400 hover:bg-white/[0.07] hover:text-white transition cursor-pointer"
          >
            <X className="h-4 w-4" />
          </button>
        </div>
        <div className="p-5">{children}</div>
      </div>
    </div>
  );
}

const VV_WING_LEFT =
  'M 12.07 23.72 Q 11.50 22.50 12.80 22.88 L 24.90 26.42 Q 26.20 26.80 26.81 28.00 L 40.59 55.00 Q 41.20 56.20 41.77 54.98 L 54.43 28.02 Q 55.00 26.80 56.30 26.42 L 68.50 22.88 Q 69.80 22.50 69.25 23.73 L 45.75 76.27 Q 45.20 77.50 43.85 77.50 L 38.55 77.50 Q 37.20 77.50 36.63 76.28 Z';
const VV_WING_RIGHT =
  'M 30.77 23.72 Q 30.20 22.50 31.50 22.88 L 43.60 26.42 Q 44.90 26.80 45.51 28.00 L 59.29 55.00 Q 59.90 56.20 60.47 54.98 L 73.13 28.02 Q 73.70 26.80 75.00 26.42 L 87.20 22.88 Q 88.50 22.50 87.95 23.73 L 64.45 76.27 Q 63.90 77.50 62.55 77.50 L 57.25 77.50 Q 55.90 77.50 55.33 76.28 Z';

export function BrandLogo({ size = 24 }: { size?: number }) {
  const uid = useId().replace(/:/g, '');
  return (
    <svg width={size} height={size} viewBox="0 0 100 100" fill="none" role="img" aria-label="vv-local">
      <defs>
        <linearGradient id={`${uid}Bg`} x1="10%" y1="6%" x2="90%" y2="96%">
          <stop offset="0%" stopColor="#5B53F0" />
          <stop offset="46%" stopColor="#3B31B4" />
          <stop offset="100%" stopColor="#19164B" />
        </linearGradient>
        <radialGradient id={`${uid}Glow`} cx="24%" cy="18%" r="72%">
          <stop offset="0%" stopColor="#818CF8" stopOpacity="0.42" />
          <stop offset="55%" stopColor="#4F46E5" stopOpacity="0.08" />
          <stop offset="100%" stopColor="#0F0E33" stopOpacity="0" />
        </radialGradient>
        <radialGradient id={`${uid}Aura`} cx="62%" cy="56%" r="36%">
          <stop offset="0%" stopColor="#38BDF8" stopOpacity="0.42" />
          <stop offset="100%" stopColor="#38BDF8" stopOpacity="0" />
        </radialGradient>
        <linearGradient id={`${uid}Rim`} x1="0%" y1="0%" x2="100%" y2="100%">
          <stop offset="0%" stopColor="#C7D2FE" stopOpacity="0.58" />
          <stop offset="50%" stopColor="#818CF8" stopOpacity="0.22" />
          <stop offset="100%" stopColor="#6366F1" stopOpacity="0.32" />
        </linearGradient>
        <linearGradient id={`${uid}Cyan`} x1="34%" y1="20%" x2="76%" y2="82%">
          <stop offset="0%" stopColor="#CCFBF1" />
          <stop offset="28%" stopColor="#7CE8FF" />
          <stop offset="72%" stopColor="#38BDF8" />
          <stop offset="100%" stopColor="#1D8FE1" />
        </linearGradient>
        <linearGradient id={`${uid}White`} x1="18%" y1="18%" x2="62%" y2="84%">
          <stop offset="0%" stopColor="#FFFFFF" />
          <stop offset="55%" stopColor="#EEF4FF" />
          <stop offset="100%" stopColor="#CBD5E8" />
        </linearGradient>
        <filter id={`${uid}Drop`} x="-20%" y="-20%" width="140%" height="140%">
          <feDropShadow dx="1.4" dy="2.6" stdDeviation="2.2" floodColor="#090B24" floodOpacity="0.48" />
        </filter>
      </defs>
      <rect x="2" y="2" width="96" height="96" rx="23" fill={`url(#${uid}Bg)`} />
      <rect x="2" y="2" width="96" height="96" rx="23" fill={`url(#${uid}Glow)`} />
      <rect x="2" y="2" width="96" height="96" rx="23" fill={`url(#${uid}Aura)`} />
      <rect x="3.5" y="3.5" width="93" height="93" rx="21.5" fill="none" stroke={`url(#${uid}Rim)`} strokeWidth="1.6" />
      <g>
        <path d={VV_WING_RIGHT} fill={`url(#${uid}Cyan)`} />
        <path d="M 30.9 23.0 L 44.5 27.1 L 59.6 57.5 L 56.7 76.2 Z" fill="#FFFFFF" opacity="0.22" />
        <path d={VV_WING_RIGHT} fill="none" stroke="#E0F7FF" strokeOpacity="0.62" strokeWidth="0.9" />
      </g>
      <g filter={`url(#${uid}Drop)`}>
        <path d={VV_WING_LEFT} fill={`url(#${uid}White)`} />
        <path d="M 12.2 23.0 L 25.8 27.1 L 40.9 57.5 L 38.0 76.2 Z" fill="#FFFFFF" opacity="0.52" />
        <path d={VV_WING_LEFT} fill="none" stroke="#FFFFFF" strokeOpacity="0.82" strokeWidth="0.9" />
      </g>
    </svg>
  );
}
