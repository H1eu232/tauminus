// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// A project row's icon (spec 7.4-R2). A GitHub project shows its owner's
// avatar once the image has loaded; until then, and when the fetch failed,
// it shows the folder icon. With Show repository avatars off, or for another
// forge, it shows the forge mark. The image is a `data:` URL the backend
// made, so the webview contacts no forge, and an image that fails to decode
// is dropped: the row never shows a broken image.

import { useEffect, useState, useSyncExternalStore } from "react";

import { cx } from "@/design/cx.ts";
import { Folder, GithubMark, GitlabMark } from "@/design/icons.tsx";
import type { ForgeView } from "@/ipc/index.ts";

import type { AvatarStore } from "./avatar-store.ts";

function ForgeMark({ forge }: { forge: ForgeView | null }) {
  // No Bitbucket mark in the icon set: its projects keep the folder.
  if (forge === "github") return <GithubMark className="shrink-0 text-muted" data-icon="github" />;
  if (forge === "gitlab") return <GitlabMark className="shrink-0 text-muted" data-icon="gitlab" />;
  return <Folder className="shrink-0 text-muted" data-icon="folder" />;
}

export function ProjectIcon({
  store,
  id,
  path,
}: {
  store: AvatarStore | undefined;
  id: string;
  path: string;
}) {
  if (!store) return <Folder className="shrink-0 text-muted" data-icon="folder" />;
  return <StoredIcon store={store} id={id} path={path} />;
}

function StoredIcon({ store, id, path }: { store: AvatarStore; id: string; path: string }) {
  const snapshot = useSyncExternalStore(store.subscribe, () => store.snapshot(id, path));
  // After every render: the store asks only for what is missing or stale.
  useEffect(() => store.request(id, path));
  // An image that failed to decode stays failed: the same bytes fail again.
  const [broken, setBroken] = useState<string | undefined>();

  const { enabled, forge, image } = snapshot;
  // Not known yet: the forge, or whether avatars are on.
  if (forge === undefined || enabled === undefined) {
    return <Folder className="shrink-0 text-muted" data-icon="folder" />;
  }
  if (!enabled || forge.forge !== "github") return <ForgeMark forge={forge.forge} />;
  // Only the backend's local image; anything else would be a request.
  if (typeof image !== "string" || !image.startsWith("data:image/") || image === broken) {
    return <Folder className="shrink-0 text-muted" data-icon="folder" />;
  }
  // Keyed by the image: a new image, or the same one mounted again after the
  // setting went off and on, waits for its own load event.
  return <Avatar key={image} image={image} onBroken={setBroken} />;
}

/** The folder icon until this `<img>` has loaded, then the image. */
function Avatar({ image, onBroken }: { image: string; onBroken: (image: string) => void }) {
  const [shown, setShown] = useState(false);
  return (
    <span
      data-avatar={shown ? "loaded" : "loading"}
      className="relative inline-grid size-4 shrink-0 place-items-center"
    >
      <Folder
        className={cx("col-start-1 row-start-1 text-muted", shown && "invisible")}
        data-icon="folder"
      />
      <img
        src={image}
        alt=""
        width={16}
        height={16}
        draggable={false}
        onLoad={() => setShown(true)}
        onError={() => onBroken(image)}
        className={cx(
          "col-start-1 row-start-1 size-4 rounded-xs object-cover transition-opacity",
          shown ? "opacity-100" : "opacity-0",
        )}
      />
    </span>
  );
}
