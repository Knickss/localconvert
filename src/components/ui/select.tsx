import {
  useCallback,
  useEffect,
  useId,
  useLayoutEffect,
  useRef,
  useState,
  type KeyboardEvent,
} from "react";
import { createPortal } from "react-dom";
import { Check, ChevronDown } from "lucide-react";

import { cn } from "@/lib/utils";

export interface SelectOption<T extends string = string> {
  value: T;
  label: string;
  description?: string;
  disabled?: boolean;
}

export interface SelectProps<T extends string = string> {
  value: T | null;
  onValueChange: (value: T) => void;
  options: SelectOption<T>[];
  placeholder?: string;
  ariaLabel?: string;
  disabled?: boolean;
  mono?: boolean;
  className?: string;
}

interface MenuPosition {
  top: number;
  left: number;
  minWidth: number;
  maxHeight: number;
}

const VIEWPORT_PADDING = 8;
const MENU_OFFSET = 4;
const PREFERRED_MAX_HEIGHT = 280;

function findNextEnabledIndex<T extends string>(
  options: SelectOption<T>[],
  startIndex: number,
  step: 1 | -1,
): number {
  if (options.length === 0) {
    return -1;
  }
  let index = startIndex;
  for (let i = 0; i < options.length; i += 1) {
    index = (index + step + options.length) % options.length;
    if (!options[index]?.disabled) {
      return index;
    }
  }
  return -1;
}

export function Select<T extends string>({
  value,
  onValueChange,
  options,
  placeholder = "Select…",
  ariaLabel,
  disabled = false,
  mono = true,
  className,
}: SelectProps<T>) {
  const listboxId = useId();
  const triggerRef = useRef<HTMLButtonElement | null>(null);
  const menuRef = useRef<HTMLDivElement | null>(null);
  const optionRefs = useRef<Array<HTMLButtonElement | null>>([]);
  const [open, setOpen] = useState(false);
  const [activeIndex, setActiveIndex] = useState(-1);
  const [position, setPosition] = useState<MenuPosition>({
    top: 0,
    left: 0,
    minWidth: 0,
    maxHeight: PREFERRED_MAX_HEIGHT,
  });

  const selectedOption = options.find((opt) => opt.value === value);

  const updateMenuPosition = useCallback(() => {
    const trigger = triggerRef.current;
    if (!trigger) {
      return;
    }
    const rect = trigger.getBoundingClientRect();
    const viewportHeight = window.innerHeight;
    const viewportWidth = window.innerWidth;

    const spaceBelow = viewportHeight - rect.bottom - VIEWPORT_PADDING;
    const spaceAbove = rect.top - VIEWPORT_PADDING;
    const estimatedHeight = Math.min(
      PREFERRED_MAX_HEIGHT,
      Math.max(options.length * 40 + 8, 80),
    );

    const openUpward = spaceBelow < estimatedHeight && spaceAbove > spaceBelow;
    const availableSpace = Math.max(
      120,
      (openUpward ? spaceAbove : spaceBelow) - MENU_OFFSET,
    );
    const maxHeight = Math.min(PREFERRED_MAX_HEIGHT, availableSpace);
    const actualHeight = Math.min(estimatedHeight, maxHeight);
    const rawTop = openUpward
      ? rect.top - actualHeight - MENU_OFFSET
      : rect.bottom + MENU_OFFSET;
    const top = Math.max(
      VIEWPORT_PADDING,
      Math.min(rawTop, viewportHeight - VIEWPORT_PADDING - actualHeight),
    );

    const minWidth = Math.max(rect.width, 136);
    const left = Math.max(
      VIEWPORT_PADDING,
      Math.min(rect.left, viewportWidth - minWidth - VIEWPORT_PADDING),
    );

    setPosition({ top, left, minWidth, maxHeight });
  }, [options.length]);

  const closeMenu = useCallback((returnFocus: boolean) => {
    setOpen(false);
    setActiveIndex(-1);
    if (returnFocus) {
      triggerRef.current?.focus();
    }
  }, []);

  const openMenu = useCallback(() => {
    if (disabled || options.length === 0) {
      return;
    }
    const selectedIdx = options.findIndex(
      (opt) => opt.value === value && !opt.disabled,
    );
    const initialIdx =
      selectedIdx >= 0 ? selectedIdx : findNextEnabledIndex(options, -1, 1);
    setActiveIndex(initialIdx);
    updateMenuPosition();
    setOpen(true);
  }, [disabled, options, updateMenuPosition, value]);

  const commitSelection = useCallback(
    (option: SelectOption<T>) => {
      if (option.disabled) {
        return;
      }
      onValueChange(option.value);
      closeMenu(true);
    },
    [closeMenu, onValueChange],
  );

  useLayoutEffect(() => {
    if (!open) {
      return;
    }
    updateMenuPosition();
  }, [open, updateMenuPosition]);

  useEffect(() => {
    if (!open) {
      return;
    }
    const activeEl = optionRefs.current[activeIndex];
    if (activeEl) {
      activeEl.scrollIntoView({ block: "nearest" });
    }
  }, [activeIndex, open]);

  useEffect(() => {
    if (!open) {
      return;
    }

    const handlePointerDown = (event: PointerEvent) => {
      const target = event.target as Node | null;
      if (!target) {
        return;
      }
      if (
        triggerRef.current?.contains(target) ||
        menuRef.current?.contains(target)
      ) {
        return;
      }
      closeMenu(false);
    };

    const handleScroll = (event: Event) => {
      const target = event.target as Node | null;
      if (target && menuRef.current?.contains(target)) {
        return;
      }
      closeMenu(false);
    };

    const handleResize = () => {
      closeMenu(false);
    };

    document.addEventListener("pointerdown", handlePointerDown);
    window.addEventListener("scroll", handleScroll, true);
    window.addEventListener("resize", handleResize);

    return () => {
      document.removeEventListener("pointerdown", handlePointerDown);
      window.removeEventListener("scroll", handleScroll, true);
      window.removeEventListener("resize", handleResize);
    };
  }, [closeMenu, open]);

  const handleKeyDown = (event: KeyboardEvent<HTMLElement>) => {
    if (disabled) {
      return;
    }

    switch (event.key) {
      case "ArrowDown": {
        event.preventDefault();
        if (!open) {
          openMenu();
        } else {
          setActiveIndex((current) => findNextEnabledIndex(options, current, 1));
        }
        break;
      }
      case "ArrowUp": {
        event.preventDefault();
        if (!open) {
          openMenu();
        } else {
          setActiveIndex((current) =>
            findNextEnabledIndex(options, current, -1),
          );
        }
        break;
      }
      case "Enter":
      case " ": {
        event.preventDefault();
        if (!open) {
          openMenu();
        } else if (activeIndex >= 0 && options[activeIndex]) {
          commitSelection(options[activeIndex]);
        }
        break;
      }
      case "Escape": {
        if (open) {
          event.preventDefault();
          closeMenu(true);
        }
        break;
      }
      case "Tab": {
        if (open) {
          closeMenu(false);
        }
        break;
      }
      default:
        break;
    }
  };

  return (
    <>
      <button
        ref={triggerRef}
        type="button"
        role="combobox"
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-controls={open ? listboxId : undefined}
        aria-label={ariaLabel}
        disabled={disabled}
        onClick={() => {
          if (open) {
            closeMenu(false);
          } else {
            openMenu();
          }
        }}
        onKeyDown={handleKeyDown}
        className={cn(
          "inline-flex min-h-11 w-full items-center justify-between gap-2 rounded-md border border-input bg-background px-3 py-1.5 text-sm font-medium text-foreground transition-colors hover:bg-muted/50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background disabled:cursor-not-allowed disabled:opacity-50 sm:min-h-9",
          className,
        )}
      >
        <span
          className={cn(
            "truncate text-xs sm:text-sm",
            selectedOption
              ? mono
                ? "font-mono"
                : "font-sans"
              : "font-sans font-normal text-muted-foreground",
          )}
        >
          {selectedOption ? selectedOption.label : placeholder}
        </span>
        <ChevronDown
          className={cn(
            "h-4 w-4 shrink-0 text-muted-foreground transition-transform",
            open && "rotate-180",
          )}
          aria-hidden="true"
        />
      </button>

      {open &&
        createPortal(
          <div
            ref={menuRef}
            id={listboxId}
            role="listbox"
            aria-label={ariaLabel}
            onKeyDown={handleKeyDown}
            style={{
              position: "fixed",
              top: position.top,
              left: position.left,
              minWidth: position.minWidth,
              maxHeight: position.maxHeight,
            }}
            className="z-50 overflow-y-auto rounded-md border bg-popover p-1 text-popover-foreground shadow-md"
          >
            {options.map((option, index) => {
              const isSelected = option.value === value;
              const isActive = index === activeIndex;
              return (
                <button
                  key={option.value}
                  ref={(el) => {
                    optionRefs.current[index] = el;
                  }}
                  type="button"
                  role="option"
                  aria-selected={isSelected}
                  disabled={option.disabled}
                  onMouseEnter={() => {
                    if (!option.disabled) {
                      setActiveIndex(index);
                    }
                  }}
                  onClick={() => commitSelection(option)}
                  className={cn(
                    "flex min-h-11 w-full items-center justify-between gap-2 rounded-sm px-2.5 py-1.5 text-left text-sm transition-colors disabled:cursor-not-allowed disabled:opacity-40 sm:min-h-9",
                    isActive && "bg-accent text-accent-foreground",
                    isSelected && !isActive && "font-medium text-foreground",
                  )}
                >
                  <span className="min-w-0">
                    <span
                      className={cn(
                        "block truncate text-xs font-medium sm:text-sm",
                        mono ? "font-mono" : "font-sans",
                      )}
                    >
                      {option.label}
                    </span>
                    {option.description && (
                      <span className="block truncate text-xs text-muted-foreground">
                        {option.description}
                      </span>
                    )}
                  </span>
                  {isSelected && (
                    <Check
                      className="h-4 w-4 shrink-0 text-primary"
                      aria-hidden="true"
                    />
                  )}
                </button>
              );
            })}
          </div>,
          document.body,
        )}
    </>
  );
}
