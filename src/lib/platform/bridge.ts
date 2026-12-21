import { isTauri } from "@tauri-apps/api/core";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { open } from "@tauri-apps/plugin-dialog";
import { getPathBasename, getPathParentDir } from "@/lib/formats/helpers";
import { inspectFiles, revealInFolder } from "@/lib/ipc/conversion";
import type { DocFormat, FileInspection } from "@/lib/types/conversion";

export interface PickedFileDescriptor {
  path: string;
  name: string;
  sizeBytes: number | null;
  parentDir: string | null;
  isNativeHandle: boolean;
  detectedFormat?: DocFormat | null;
  isDirectory?: boolean;
  inspectionError?: string | null;
}

export type FileDropEvent =
  | { type: "enter"; paths: string[] }
  | { type: "leave" }
  | { type: "drop"; files: PickedFileDescriptor[] };

export type Unsubscribe = () => void;

export interface PlatformBridge {
  readonly isNativeRuntime: boolean;
  pickDocumentFiles: (
    allowedExtensions: string[],
  ) => Promise<PickedFileDescriptor[]>;
  pickOutputDirectory: (defaultPath?: string) => Promise<string | null>;
  subscribeFileDrop: (
    handler: (event: FileDropEvent) => void,
  ) => Promise<Unsubscribe>;
  revealOutputFile: (path: string) => Promise<boolean>;
}

function descriptorFromInspection(
  entry: FileInspection,
): PickedFileDescriptor {
  return {
    path: entry.path,
    name: entry.name || getPathBasename(entry.path),
    sizeBytes: entry.sizeBytes,
    parentDir: entry.parentDir ?? getPathParentDir(entry.path),
    isNativeHandle: true,
    detectedFormat: entry.detectedFormat,
    isDirectory: entry.isDirectory,
    inspectionError: entry.error,
  };
}

async function buildNativeDescriptors(
  paths: string[],
): Promise<PickedFileDescriptor[]> {
  if (paths.length === 0) {
    return [];
  }

  try {
    const inspected = await inspectFiles(paths);
    return inspected.map(descriptorFromInspection);
  } catch {
    return paths.map((filePath) => ({
      path: filePath,
      name: getPathBasename(filePath),
      sizeBytes: null,
      parentDir: getPathParentDir(filePath),
      isNativeHandle: true,
      detectedFormat: undefined,
      isDirectory: false,
      inspectionError: null,
    }));
  }
}

function buildBrowserDescriptors(
  fileList: FileList | null,
): PickedFileDescriptor[] {
  if (!fileList || fileList.length === 0) {
    return [];
  }
  const descriptors: PickedFileDescriptor[] = [];
  for (let i = 0; i < fileList.length; i += 1) {
    const file = fileList.item(i);
    if (!file) {
      continue;
    }
    descriptors.push({
      path: file.name,
      name: file.name,
      sizeBytes: typeof file.size === "number" ? file.size : null,
      parentDir: null,
      isNativeHandle: false,
    });
  }
  return descriptors;
}

function pickFilesViaBrowserInput(
  allowedExtensions: string[],
): Promise<PickedFileDescriptor[]> {
  return new Promise((resolve) => {
    const input = document.createElement("input");
    input.type = "file";
    input.multiple = true;
    input.style.display = "none";

    if (allowedExtensions.length > 0) {
      input.accept = allowedExtensions
        .map((ext) => (ext.startsWith(".") ? ext : `.${ext}`))
        .join(",");
    }

    let settled = false;
    const cleanup = () => {
      input.removeEventListener("change", handleChange);
      input.removeEventListener("cancel", handleCancel);
      input.remove();
    };

    const finish = (files: PickedFileDescriptor[]) => {
      if (settled) {
        return;
      }
      settled = true;
      cleanup();
      resolve(files);
    };

    const handleChange = () => {
      finish(buildBrowserDescriptors(input.files));
    };

    const handleCancel = () => {
      finish([]);
    };

    input.addEventListener("change", handleChange);
    input.addEventListener("cancel", handleCancel);
    document.body.appendChild(input);
    input.click();
  });
}

function hasDraggedFiles(event: DragEvent): boolean {
  const types = event.dataTransfer?.types;
  if (!types) {
    return false;
  }
  return Array.from(types).includes("Files");
}

function subscribeBrowserFileDrop(
  handler: (event: FileDropEvent) => void,
): Unsubscribe {
  let dragDepth = 0;

  const handleDragEnter = (event: DragEvent) => {
    if (!hasDraggedFiles(event)) {
      return;
    }
    event.preventDefault();
    dragDepth += 1;
    if (dragDepth === 1) {
      handler({ type: "enter", paths: [] });
    }
  };

  const handleDragOver = (event: DragEvent) => {
    if (!hasDraggedFiles(event)) {
      return;
    }
    event.preventDefault();
    if (event.dataTransfer) {
      event.dataTransfer.dropEffect = "copy";
    }
  };

  const handleDragLeave = (event: DragEvent) => {
    if (dragDepth === 0) {
      return;
    }
    event.preventDefault();
    dragDepth = Math.max(0, dragDepth - 1);
    if (dragDepth === 0) {
      handler({ type: "leave" });
    }
  };

  const handleDrop = (event: DragEvent) => {
    if (!hasDraggedFiles(event)) {
      return;
    }
    event.preventDefault();
    dragDepth = 0;
    const files = buildBrowserDescriptors(event.dataTransfer?.files ?? null);
    handler({ type: "drop", files });
  };

  window.addEventListener("dragenter", handleDragEnter);
  window.addEventListener("dragover", handleDragOver);
  window.addEventListener("dragleave", handleDragLeave);
  window.addEventListener("drop", handleDrop);

  return () => {
    window.removeEventListener("dragenter", handleDragEnter);
    window.removeEventListener("dragover", handleDragOver);
    window.removeEventListener("dragleave", handleDragLeave);
    window.removeEventListener("drop", handleDrop);
  };
}

export async function pickDocumentFiles(
  allowedExtensions: string[],
): Promise<PickedFileDescriptor[]> {
  if (!isTauri()) {
    return pickFilesViaBrowserInput(allowedExtensions);
  }

  const selection = await open({
    multiple: true,
    directory: false,
    title: "Select documents to convert",
    filters:
      allowedExtensions.length > 0
        ? [{ name: "Supported Documents", extensions: allowedExtensions }]
        : undefined,
  });

  if (selection === null) {
    return [];
  }

  const paths = Array.isArray(selection) ? selection : [selection];
  return buildNativeDescriptors(paths);
}

export async function pickOutputDirectory(
  defaultPath?: string,
): Promise<string | null> {
  if (!isTauri()) {
    return null;
  }

  const selection = await open({
    directory: true,
    multiple: false,
    title: "Select output folder",
    defaultPath,
  });

  return typeof selection === "string" ? selection : null;
}

export async function subscribeFileDrop(
  handler: (event: FileDropEvent) => void,
): Promise<Unsubscribe> {
  if (!isTauri()) {
    return subscribeBrowserFileDrop(handler);
  }

  const unlisten = await getCurrentWebview().onDragDropEvent((event) => {
    const payload = event.payload;
    if (payload.type === "enter") {
      handler({ type: "enter", paths: payload.paths });
      return;
    }
    if (payload.type === "leave") {
      handler({ type: "leave" });
      return;
    }
    if (payload.type === "drop") {
      void buildNativeDescriptors(payload.paths).then((files) => {
        handler({ type: "drop", files });
      });
    }
  });

  return unlisten;
}

export async function revealOutputFile(path: string): Promise<boolean> {
  if (!isTauri()) {
    return false;
  }

  try {
    await revealInFolder(path);
    return true;
  } catch {
    return false;
  }
}

export const platformBridge: PlatformBridge = {
  get isNativeRuntime() {
    return isTauri();
  },
  pickDocumentFiles,
  pickOutputDirectory,
  subscribeFileDrop,
  revealOutputFile,
};
