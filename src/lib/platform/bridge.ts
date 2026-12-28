import { isTauri } from "@tauri-apps/api/core";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { open } from "@tauri-apps/plugin-dialog";
import { getPathBasename, getPathParentDir } from "@/lib/formats/helpers";
import { inspectAudioFiles } from "@/lib/ipc/audio-conversion";
import { inspectFiles, revealInFolder } from "@/lib/ipc/conversion";
import { inspectImageFiles } from "@/lib/ipc/image-conversion";
import { inspectVideoFiles } from "@/lib/ipc/video-conversion";
import type { AudioFileInspection, AudioFormat } from "@/lib/types/audio";
import type { DocFormat, FileInspection } from "@/lib/types/conversion";
import type { ImageFileInspection, ImageFormat } from "@/lib/types/image";
import type { VideoFileInspection, VideoFormat } from "@/lib/types/video";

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

export interface PickedImageDescriptor {
  path: string;
  name: string;
  sizeBytes: number | null;
  parentDir: string | null;
  isNativeHandle: boolean;
  detectedFormat?: ImageFormat | null;
  width?: number | null;
  height?: number | null;
  isDirectory?: boolean;
  inspectionError?: string | null;
}

export interface PickedAudioDescriptor {
  path: string;
  name: string;
  sizeBytes: number | null;
  parentDir: string | null;
  isNativeHandle: boolean;
  detectedFormat?: AudioFormat | null;
  durationMs?: number | null;
  sampleRateHz?: number | null;
  channels?: number | null;
  bitrateKbps?: number | null;
  supported?: boolean;
  isDirectory?: boolean;
  inspectionError?: string | null;
}

export interface PickedVideoDescriptor {
  path: string;
  name: string;
  sizeBytes: number | null;
  parentDir: string | null;
  isNativeHandle: boolean;
  detectedFormat?: VideoFormat | null;
  width?: number | null;
  height?: number | null;
  durationMs?: number | null;
  fps?: number | null;
  frameCount?: number | null;
  videoCodec?: string | null;
  audioCodec?: string | null;
  hasAudioTrack?: boolean | null;
  supported?: boolean;
  isDirectory?: boolean;
  inspectionError?: string | null;
}

export type FileDropEvent =
  | { type: "enter"; paths: string[] }
  | { type: "leave" }
  | { type: "drop"; files: PickedFileDescriptor[] };

export type ImageFileDropEvent =
  | { type: "enter"; paths: string[] }
  | { type: "leave" }
  | { type: "drop"; files: PickedImageDescriptor[] };

export type AudioFileDropEvent =
  | { type: "enter"; paths: string[] }
  | { type: "leave" }
  | { type: "drop"; files: PickedAudioDescriptor[] };

export type VideoFileDropEvent =
  | { type: "enter"; paths: string[] }
  | { type: "leave" }
  | { type: "drop"; files: PickedVideoDescriptor[] };

type GenericDropEvent<T> =
  | { type: "enter"; paths: string[] }
  | { type: "leave" }
  | { type: "drop"; files: T[] };

export type Unsubscribe = () => void;

export interface PlatformBridge {
  readonly isNativeRuntime: boolean;
  pickDocumentFiles: (
    allowedExtensions: string[],
  ) => Promise<PickedFileDescriptor[]>;
  pickImageFiles: (
    allowedExtensions: string[],
  ) => Promise<PickedImageDescriptor[]>;
  pickAudioFiles: (
    allowedExtensions: string[],
  ) => Promise<PickedAudioDescriptor[]>;
  pickVideoFiles: (
    allowedExtensions: string[],
  ) => Promise<PickedVideoDescriptor[]>;
  pickOutputDirectory: (defaultPath?: string) => Promise<string | null>;
  subscribeFileDrop: (
    handler: (event: FileDropEvent) => void,
  ) => Promise<Unsubscribe>;
  subscribeImageFileDrop: (
    handler: (event: ImageFileDropEvent) => void,
  ) => Promise<Unsubscribe>;
  subscribeAudioFileDrop: (
    handler: (event: AudioFileDropEvent) => void,
  ) => Promise<Unsubscribe>;
  subscribeVideoFileDrop: (
    handler: (event: VideoFileDropEvent) => void,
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

function descriptorFromImageInspection(
  entry: ImageFileInspection,
): PickedImageDescriptor {
  return {
    path: entry.path,
    name: entry.name || getPathBasename(entry.path),
    sizeBytes: entry.sizeBytes,
    parentDir: entry.parentDir ?? getPathParentDir(entry.path),
    isNativeHandle: true,
    detectedFormat: entry.detectedFormat,
    width: entry.width,
    height: entry.height,
    isDirectory: entry.isDirectory,
    inspectionError: entry.error,
  };
}

function descriptorFromAudioInspection(
  entry: AudioFileInspection,
): PickedAudioDescriptor {
  return {
    path: entry.path,
    name: entry.name || getPathBasename(entry.path),
    sizeBytes: entry.sizeBytes,
    parentDir: entry.parentDir ?? getPathParentDir(entry.path),
    isNativeHandle: true,
    detectedFormat: entry.detectedFormat,
    durationMs: entry.durationMs,
    sampleRateHz: entry.sampleRateHz,
    channels: entry.channels,
    bitrateKbps: entry.bitrateKbps,
    supported: entry.supported,
    isDirectory: entry.isDirectory,
    inspectionError: entry.error,
  };
}

function descriptorFromVideoInspection(
  entry: VideoFileInspection,
): PickedVideoDescriptor {
  return {
    path: entry.path,
    name: entry.name || getPathBasename(entry.path),
    sizeBytes: entry.sizeBytes,
    parentDir: entry.parentDir ?? getPathParentDir(entry.path),
    isNativeHandle: true,
    detectedFormat: entry.detectedFormat,
    width: entry.width,
    height: entry.height,
    durationMs: entry.durationMs,
    fps: entry.fps,
    frameCount: entry.frameCount,
    videoCodec: entry.videoCodec,
    audioCodec: entry.audioCodec,
    hasAudioTrack: entry.hasAudioTrack,
    supported: entry.supported,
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

async function buildNativeImageDescriptors(
  paths: string[],
): Promise<PickedImageDescriptor[]> {
  if (paths.length === 0) {
    return [];
  }

  try {
    const inspected = await inspectImageFiles(paths);
    return inspected.map(descriptorFromImageInspection);
  } catch {
    return paths.map((filePath) => ({
      path: filePath,
      name: getPathBasename(filePath),
      sizeBytes: null,
      parentDir: getPathParentDir(filePath),
      isNativeHandle: true,
      detectedFormat: undefined,
      width: null,
      height: null,
      isDirectory: false,
      inspectionError: null,
    }));
  }
}

async function buildNativeAudioDescriptors(
  paths: string[],
): Promise<PickedAudioDescriptor[]> {
  if (paths.length === 0) {
    return [];
  }

  try {
    const inspected = await inspectAudioFiles(paths);
    return inspected.map(descriptorFromAudioInspection);
  } catch {
    return paths.map((filePath) => ({
      path: filePath,
      name: getPathBasename(filePath),
      sizeBytes: null,
      parentDir: getPathParentDir(filePath),
      isNativeHandle: true,
      detectedFormat: undefined,
      durationMs: null,
      sampleRateHz: null,
      channels: null,
      bitrateKbps: null,
      isDirectory: false,
      inspectionError: null,
    }));
  }
}

async function buildNativeVideoDescriptors(
  paths: string[],
): Promise<PickedVideoDescriptor[]> {
  if (paths.length === 0) {
    return [];
  }

  try {
    const inspected = await inspectVideoFiles(paths);
    return inspected.map(descriptorFromVideoInspection);
  } catch {
    return paths.map((filePath) => ({
      path: filePath,
      name: getPathBasename(filePath),
      sizeBytes: null,
      parentDir: getPathParentDir(filePath),
      isNativeHandle: true,
      detectedFormat: undefined,
      width: null,
      height: null,
      durationMs: null,
      fps: null,
      frameCount: null,
      videoCodec: null,
      audioCodec: null,
      hasAudioTrack: null,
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

function buildBrowserImageDescriptors(
  fileList: FileList | null,
): PickedImageDescriptor[] {
  if (!fileList || fileList.length === 0) {
    return [];
  }
  const descriptors: PickedImageDescriptor[] = [];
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
      width: null,
      height: null,
    });
  }
  return descriptors;
}

function buildBrowserAudioDescriptors(
  fileList: FileList | null,
): PickedAudioDescriptor[] {
  if (!fileList || fileList.length === 0) {
    return [];
  }
  const descriptors: PickedAudioDescriptor[] = [];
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
      durationMs: null,
      sampleRateHz: null,
      channels: null,
      bitrateKbps: null,
    });
  }
  return descriptors;
}

function buildBrowserVideoDescriptors(
  fileList: FileList | null,
): PickedVideoDescriptor[] {
  if (!fileList || fileList.length === 0) {
    return [];
  }
  const descriptors: PickedVideoDescriptor[] = [];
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
      width: null,
      height: null,
      durationMs: null,
      fps: null,
      frameCount: null,
      videoCodec: null,
      audioCodec: null,
      hasAudioTrack: null,
    });
  }
  return descriptors;
}

function pickFilesViaBrowserInput<T>(
  allowedExtensions: string[],
  mapFiles: (fileList: FileList | null) => T[],
): Promise<T[]> {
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

    const finish = (files: T[]) => {
      if (settled) {
        return;
      }
      settled = true;
      cleanup();
      resolve(files);
    };

    const handleChange = () => {
      finish(mapFiles(input.files));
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

function subscribeBrowserFileDrop<T>(
  mapFiles: (fileList: FileList | null) => T[],
  handler: (event: GenericDropEvent<T>) => void,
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
    const files = mapFiles(event.dataTransfer?.files ?? null);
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
    return pickFilesViaBrowserInput(allowedExtensions, buildBrowserDescriptors);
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

export async function pickImageFiles(
  allowedExtensions: string[],
): Promise<PickedImageDescriptor[]> {
  if (!isTauri()) {
    return pickFilesViaBrowserInput(
      allowedExtensions,
      buildBrowserImageDescriptors,
    );
  }

  const selection = await open({
    multiple: true,
    directory: false,
    title: "Select images to convert",
    filters:
      allowedExtensions.length > 0
        ? [{ name: "Supported Images", extensions: allowedExtensions }]
        : undefined,
  });

  if (selection === null) {
    return [];
  }

  const paths = Array.isArray(selection) ? selection : [selection];
  return buildNativeImageDescriptors(paths);
}

export async function pickAudioFiles(
  allowedExtensions: string[],
): Promise<PickedAudioDescriptor[]> {
  if (!isTauri()) {
    return pickFilesViaBrowserInput(
      allowedExtensions,
      buildBrowserAudioDescriptors,
    );
  }

  const selection = await open({
    multiple: true,
    directory: false,
    title: "Select audio or video files",
    filters:
      allowedExtensions.length > 0
        ? [{ name: "Supported Audio & Video", extensions: allowedExtensions }]
        : undefined,
  });

  if (selection === null) {
    return [];
  }

  const paths = Array.isArray(selection) ? selection : [selection];
  return buildNativeAudioDescriptors(paths);
}

export async function pickVideoFiles(
  allowedExtensions: string[],
): Promise<PickedVideoDescriptor[]> {
  if (!isTauri()) {
    return pickFilesViaBrowserInput(
      allowedExtensions,
      buildBrowserVideoDescriptors,
    );
  }

  const selection = await open({
    multiple: true,
    directory: false,
    title: "Select videos to convert",
    filters:
      allowedExtensions.length > 0
        ? [{ name: "Supported Videos & GIFs", extensions: allowedExtensions }]
        : undefined,
  });

  if (selection === null) {
    return [];
  }

  const paths = Array.isArray(selection) ? selection : [selection];
  return buildNativeVideoDescriptors(paths);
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
    return subscribeBrowserFileDrop(buildBrowserDescriptors, handler);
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

export async function subscribeImageFileDrop(
  handler: (event: ImageFileDropEvent) => void,
): Promise<Unsubscribe> {
  if (!isTauri()) {
    return subscribeBrowserFileDrop(buildBrowserImageDescriptors, handler);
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
      void buildNativeImageDescriptors(payload.paths).then((files) => {
        handler({ type: "drop", files });
      });
    }
  });

  return unlisten;
}

export async function subscribeAudioFileDrop(
  handler: (event: AudioFileDropEvent) => void,
): Promise<Unsubscribe> {
  if (!isTauri()) {
    return subscribeBrowserFileDrop(buildBrowserAudioDescriptors, handler);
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
      void buildNativeAudioDescriptors(payload.paths).then((files) => {
        handler({ type: "drop", files });
      });
    }
  });

  return unlisten;
}

export async function subscribeVideoFileDrop(
  handler: (event: VideoFileDropEvent) => void,
): Promise<Unsubscribe> {
  if (!isTauri()) {
    return subscribeBrowserFileDrop(buildBrowserVideoDescriptors, handler);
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
      void buildNativeVideoDescriptors(payload.paths).then((files) => {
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
  pickImageFiles,
  pickAudioFiles,
  pickVideoFiles,
  pickOutputDirectory,
  subscribeFileDrop,
  subscribeImageFileDrop,
  subscribeAudioFileDrop,
  subscribeVideoFileDrop,
  revealOutputFile,
};
