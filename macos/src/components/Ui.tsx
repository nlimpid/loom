// Reusable Magpie-inspired UI primitives built strictly on `macos/theme.json`
// tokens and verified `nsh` / `nsh/base` components.
// All prop and signal reads live inside JSX expressions so fine-grained
// reactivity tracks every update cleanly.

import { Text, View, type JSX } from "nsh";
import { Button, Switch } from "nsh/base";
import { copiedKey, copyWithFeedback } from "../store";

export const FIELD_CLASS =
  "rounded-lg border border-input bg-background px-3 py-1.5 text-[12.5px] text-foreground placeholder:text-muted-foreground";

export const COMPACT_FIELD_CLASS =
  "rounded-lg border border-input bg-background px-2.5 py-1 text-[12px] text-foreground placeholder:text-muted-foreground";

export type MarkState = "connected" | "idle" | "error" | "off";

function markClass(state: MarkState): string {
  if (state === "connected") return "size-2 shrink-0 rounded-full bg-primary";
  if (state === "idle") return "size-2 shrink-0 rounded-full border border-primary bg-accent";
  if (state === "error") return "size-2 shrink-0 rounded-full bg-destructive";
  return "size-2 shrink-0 rounded-full border border-muted-foreground/60 bg-transparent";
}

/**
 * State indicator following AGENTS.md: off is always a hollow ring, never
 * merely a dimmer fill.
 */
export function StatusMark(props: { state: MarkState }) {
  return <View class={markClass(props.state)} />;
}

function pressContainerClass(
  variant: "primary" | "secondary" | "ghost" | "danger",
  compact: boolean,
  disabled: boolean,
): string {
  const pad = compact ? "px-2.5 py-1" : "px-3 py-1.5";
  const bg =
    variant === "primary"
      ? "bg-primary active:opacity-80"
      : variant === "ghost"
        ? "bg-transparent hover:bg-secondary active:opacity-70"
        : "bg-secondary hover:bg-secondary/70 active:opacity-75";
  return `shrink-0 rounded-lg ${pad} ${bg}${disabled ? " opacity-50" : ""}`;
}

function pressTextClass(
  variant: "primary" | "secondary" | "ghost" | "danger",
  compact: boolean,
): string {
  const size = compact ? "text-[11.5px]" : "text-[12.5px]";
  const ink =
    variant === "primary"
      ? "text-primary-foreground"
      : variant === "danger"
        ? "text-destructive"
        : "text-secondary-foreground";
  return `${size} font-medium ${ink}`;
}

export function Press(props: {
  label: string;
  onPress: () => void;
  variant?: "primary" | "secondary" | "ghost" | "danger";
  compact?: boolean;
  disabled?: boolean;
}) {
  return (
    <Button
      accessibilityLabel={props.label}
      onPress={() => {
        if (!props.disabled) props.onPress();
      }}
      class={pressContainerClass(props.variant ?? "secondary", Boolean(props.compact), Boolean(props.disabled))}
    >
      <Text class={pressTextClass(props.variant ?? "secondary", Boolean(props.compact))}>
        {props.label}
      </Text>
    </Button>
  );
}

function chipBoxClass(tone: "neutral" | "accent" | "danger" | "outline"): string {
  if (tone === "accent") return "shrink-0 rounded-md px-1.5 py-0.5 bg-accent";
  if (tone === "outline") return "shrink-0 rounded-md px-1.5 py-0.5 border border-border bg-transparent";
  return "shrink-0 rounded-md px-1.5 py-0.5 bg-secondary";
}

function chipTextClass(tone: "neutral" | "accent" | "danger" | "outline", mono: boolean): string {
  const ink =
    tone === "accent"
      ? "text-accent-foreground"
      : tone === "danger"
        ? "text-destructive"
        : "text-muted-foreground";
  return `${mono ? "font-mono " : ""}text-[11px] font-medium ${ink}`;
}

export function Chip(props: {
  label: string;
  tone?: "neutral" | "accent" | "danger" | "outline";
  mono?: boolean;
}) {
  return (
    <View class={chipBoxClass(props.tone ?? "neutral")}>
      <Text
        class={chipTextClass(props.tone ?? "neutral", Boolean(props.mono))}
        style={{ numberOfLines: 1 }}
      >
        {props.label}
      </Text>
    </View>
  );
}

export function FilterPill(props: {
  label: string;
  active: boolean;
  count?: number;
  onPress: () => void;
}) {
  return (
    <Button
      accessibilityLabel={props.label}
      onPress={props.onPress}
      class={`shrink-0 flex-row items-center gap-1.5 rounded-lg px-2.5 py-1 ${
        props.active ? "bg-accent" : "border border-border bg-card hover:bg-secondary"
      }`}
    >
      <Text
        class={`text-[12px] font-medium ${
          props.active ? "text-accent-foreground" : "text-muted-foreground"
        }`}
      >
        {props.label}
      </Text>
      {props.count !== undefined ? (
        <Text
          class={`text-[11px] ${
            props.active ? "text-accent-foreground/80" : "text-muted-foreground/80"
          }`}
        >
          {String(props.count)}
        </Text>
      ) : null}
    </Button>
  );
}

export function ToggleSwitch(props: {
  checked: boolean;
  onChange: (checked: boolean) => void;
  label: string;
}) {
  return (
    <Switch
      checked={props.checked}
      onChange={({ checked }) => props.onChange(checked)}
      accessibilityLabel={props.label}
      trackClass="h-5 w-9 shrink-0 rounded-full bg-muted p-0.5 checked:bg-primary"
      thumbClass="size-4 rounded-full bg-card shadow-sm checked:translate-x-4"
    />
  );
}

export function SectionLabel(props: { label: string; right?: JSX.Element }) {
  return (
    <View class="flex-row items-center justify-between gap-2">
      <Text class="text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
        {props.label}
      </Text>
      {props.right ?? null}
    </View>
  );
}

export function Labeled(props: { label: string; hint?: string; children: JSX.Element }) {
  return (
    <View class="gap-1">
      <View class="flex-row items-center justify-between gap-2">
        <Text class="text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
          {props.label}
        </Text>
        {props.hint ? (
          <Text class="text-[11px] text-muted-foreground" style={{ numberOfLines: 1 }}>
            {props.hint}
          </Text>
        ) : null}
      </View>
      {props.children}
    </View>
  );
}

export function MetaRow(props: { label: string; value: string; mono?: boolean }) {
  return (
    <View class="flex-row items-start gap-3">
      <Text class="w-24 shrink-0 text-[12px] text-muted-foreground">{props.label}</Text>
      <Text
        class={`min-w-0 flex-1 ${props.mono ? "font-mono text-[11.5px]" : "text-[12.5px]"} text-foreground`}
        style={{ numberOfLines: 2 }}
      >
        {props.value}
      </Text>
    </View>
  );
}

export function CopyStrip(props: {
  copyKey: string;
  text: string;
  label?: string;
  toastLabel?: string;
  compact?: boolean;
}) {
  return (
    <View
      class={`flex-row items-center gap-2 rounded-lg border border-border bg-secondary/70 ${
        props.compact ? "px-2.5 py-1.5" : "px-3 py-2"
      }`}
    >
      {props.label ? (
        <Text class="shrink-0 text-[11px] font-medium uppercase tracking-wide text-muted-foreground">
          {props.label}
        </Text>
      ) : null}
      <Text
        class="min-w-0 flex-1 font-mono text-[11.5px] text-foreground"
        style={{ numberOfLines: 1 }}
      >
        {props.text}
      </Text>
      <Press
        label={copiedKey() === props.copyKey ? "Copied" : "Copy"}
        compact
        variant={copiedKey() === props.copyKey ? "primary" : "secondary"}
        onPress={() => void copyWithFeedback(props.copyKey, props.text, props.toastLabel)}
      />
    </View>
  );
}

export function EmptyState(props: {
  title: string;
  body: string;
  actionLabel?: string;
  onAction?: () => void;
}) {
  return (
    <View class="items-center gap-2 rounded-xl border border-border bg-card px-6 py-10">
      <Text class="text-[13.5px] font-medium text-foreground">{props.title}</Text>
      <Text class="max-w-[420px] text-center text-[12.5px] leading-5 text-muted-foreground">
        {props.body}
      </Text>
      {props.actionLabel && props.onAction ? (
        <View class="pt-2">
          <Press label={props.actionLabel} variant="primary" onPress={props.onAction} />
        </View>
      ) : null}
    </View>
  );
}
