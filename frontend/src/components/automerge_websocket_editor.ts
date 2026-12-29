import { useLocation } from 'wouter';
import { useEffect, useRef, useState } from 'react';
import { Editor, createEditor } from 'slate';
import { withHistory, HistoryEditor } from 'slate-history';
import { withReact } from 'slate-react';
import { withAutomergeDoc } from 'slate-automerge-doc';
import { next as Automerge, Change } from '@automerge/automerge';
import ReconnectingWebSocket from 'reconnecting-websocket';
import { useDebugMode } from 'transcribee-ui-common/utils/debug_mode';
import { sleep } from 'transcribee-ui-common/utils/sleep';
import { Document, Paragraph } from 'transcribee-ui-common/editor/types';
import { migrateDocument } from 'transcribee-ui-common/editor/migrate_document';

enum MessageSyncType {
  Change = 1,
  ChangeBacklogComplete = 2,
  FullDoc = 3,
}

export function useAutomergeWebsocketEditor(
  url: string,
  { onInitialSyncComplete }: { onInitialSyncComplete: (editor?: Editor) => void },
): [Editor | undefined, Paragraph[] | undefined, boolean, Date] {
  const debug = useDebugMode();
  const sentChanges = useRef<Set<string>>(new Set());
  const [editorAndInitialValue, setEditorAndInitialValue] = useState<null | {
    editor: Editor;
    initialValue: Paragraph[];
  }>(null);
  const editorRef = useRef<Editor>(undefined);
  if (editorRef.current !== editorAndInitialValue?.editor)
    editorRef.current = editorAndInitialValue?.editor;
  const wsRef = useRef<ReconnectingWebSocket | null>(null);

  const updateSentTimeWhenSent = () => {
    (async () => {
      while (true) {
        if (!wsRef.current) return;
        if (wsRef.current.readyState !== ReconnectingWebSocket.OPEN) return;

        if (wsRef.current.bufferedAmount === 0) return setlastSentTime(new Date());

        await sleep();
      }
    })();
  };

  function sendDocChange(newDoc: Document) {
    const lastChange = Automerge.getLastLocalChange(newDoc);
    if (lastChange && wsRef.current) {
      const decoded = Automerge.decodeChange(lastChange);
      if (!sentChanges.current.has(decoded.hash)) {
        wsRef.current.send(lastChange);
        sentChanges.current.add(decoded.hash);

        updateSentTimeWhenSent();
      }
    }
  }

  const [_, navigate] = useLocation();

  const [isConnected, setIsConnected] = useState(false);
  const [lastSentTime, setlastSentTime] = useState(new Date(0));

  useEffect(() => {
    const ws = new ReconnectingWebSocket(url, [], { debug });

    let bytesReceived = 0;
    let doc = Automerge.init();

    const createNewEditor = (doc: Automerge.Doc<Document>) => {
      const baseEditor = createEditor();
      const editorWithReact = withReact(baseEditor);
      const editor = withHistory(withAutomergeDoc(editorWithReact, Automerge.init()));
      editor.addDocChangeListener(sendDocChange);

      const migratedDoc = migrateDocument(doc as Automerge.Doc<Document>);
      sendDocChange(migratedDoc);
      editor.doc = migratedDoc;

      onInitialSyncComplete(editor);
      setEditorAndInitialValue((oldValue) => {
        oldValue?.editor.removeDocChangeListener(sendDocChange);
        const initialValue =
          migratedDoc.children !== undefined
            ? JSON.parse(JSON.stringify(migratedDoc.children))
            : [];
        return { editor: editor, initialValue: initialValue };
      });
    };

    const onMessage = async (event: MessageEvent) => {
      const msg_data = new Uint8Array(await event.data.arrayBuffer());
      bytesReceived += msg_data.length;

      const applyAutomergeChangesToSlate = (changes: Change[]) => {
        if (!editorRef.current) {
          return;
        }
        const [newDoc] = Automerge.applyChanges(editorRef.current.doc, changes);
        console.time('setDoc');
        HistoryEditor.withoutSaving(editorRef.current, () => {
          editorRef.current?.setDoc(newDoc);
        });
        console.timeEnd('setDoc');
      };

      const msg_type = msg_data[0];
      const msg = msg_data.slice(1);
      if (msg_type === MessageSyncType.Change) {
        if (
          !editorRef.current ||
          Automerge.decodeChange(msg).actor == Automerge.getActorId(editorRef.current.doc)
        ) {
          return;
        } else {
          applyAutomergeChangesToSlate([msg]);
        }
      } else if (msg_type === MessageSyncType.ChangeBacklogComplete) {
        console.info('backlog complete');
        onInitialSyncComplete(editorRef.current);
      } else if (msg_type === MessageSyncType.FullDoc) {
        console.info('Received new document');
        console.time('automerge load full doc');
        const newDoc = Automerge.load(msg, { allowMissingChanges: true });
        console.timeEnd('automerge load full doc');
        if (!editorRef.current) {
          doc = newDoc;
          createNewEditor(doc as Automerge.Doc<Document>);
        } else {
          console.time('transferring automerge changes from one to the other doc');
          const changes = Automerge.getChangesSince(newDoc, Automerge.getHeads(doc));
          applyAutomergeChangesToSlate(changes);
        }
        console.info(`ws: ${(bytesReceived / 1e6).toFixed(2)} MB recieved so far`);
        console.info('Loaded new document');
      }
    };
    ws.addEventListener('message', (msg) => {
      onMessage(msg).catch((e) => {
        alert(`error while loading automerge message occured: ${e}`);
        navigate('/');
      });
    });

    wsRef.current = ws;

    ws.addEventListener('open', () => {
      setIsConnected(true);
      updateSentTimeWhenSent();
    });

    ws.addEventListener('close', () => setIsConnected(false));

    return () => {
      wsRef.current = null;
      ws.close();
    };
  }, [url, setEditorAndInitialValue]);

  return [
    editorAndInitialValue?.editor,
    editorAndInitialValue?.initialValue,
    isConnected,
    lastSentTime,
  ];
}
