"use client";

import * as DropdownMenu from "@radix-ui/react-dropdown-menu";

import { CheckIcon, ChevronDownIcon } from "@/components/icons";

export interface GlassSelectOption {
  value: string;
  label: string;
}

export function GlassSelect({
  value,
  options,
  disabled = false,
  ariaLabel,
  onChange,
}: {
  value: string;
  options: readonly GlassSelectOption[];
  disabled?: boolean;
  ariaLabel: string;
  onChange: (value: string) => void;
}) {
  const current = options.find((opt) => opt.value === value) ?? options[0];
  return (
    <DropdownMenu.Root>
      <DropdownMenu.Trigger asChild disabled={disabled}>
        <button
          type="button"
          aria-label={ariaLabel}
          disabled={disabled}
          className="flex w-full items-center justify-between gap-2 rounded-xl border border-white/[0.08] bg-white/[0.04] px-3 py-2 text-left text-ui text-[var(--text)] outline-none transition hover:border-white/[0.16] hover:bg-white/[0.06] focus-visible:border-[var(--accent)]/60 disabled:cursor-not-allowed disabled:opacity-60 data-[state=open]:border-[var(--accent)]/60 data-[state=open]:bg-white/[0.07]"
        >
          <span className="truncate">{current?.label ?? value}</span>
          <ChevronDownIcon className="size-3.5 shrink-0 text-white/45" />
        </button>
      </DropdownMenu.Trigger>
      <DropdownMenu.Portal>
        <DropdownMenu.Content
          align="start"
          sideOffset={6}
          collisionPadding={12}
          className="menu-surface z-[70] max-h-64 min-w-[var(--radix-dropdown-menu-trigger-width)] overflow-auto p-1"
        >
          {options.map((opt) => {
            const active = opt.value === value;
            return (
              <DropdownMenu.Item
                key={opt.value}
                onSelect={() => onChange(opt.value)}
                className="glass-row nav-item flex cursor-pointer items-center gap-2 px-3 py-2 text-ui outline-none data-[highlighted]:!bg-[var(--glass-fill-hover)]"
              >
                <span className="flex size-4 shrink-0 items-center justify-center">
                  {active && <CheckIcon className="size-3.5 text-[var(--info)]" />}
                </span>
                <span className={`truncate ${active ? "font-medium text-white" : "text-white/75"}`}>
                  {opt.label}
                </span>
              </DropdownMenu.Item>
            );
          })}
        </DropdownMenu.Content>
      </DropdownMenu.Portal>
    </DropdownMenu.Root>
  );
}
