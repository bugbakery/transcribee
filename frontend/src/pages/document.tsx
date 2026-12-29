import { RouteComponentProps, useLocation } from 'wouter';
import { IoIosArrowBack } from 'react-icons/io';
import { MeButton, TopBar, TopBarPart, TopBarTitle } from '../components/top_bar';
import {
  IconButton,
  PrimaryButton,
  SecondaryButton,
} from 'transcribee-ui-common/components/button';
import { TranscriptionEditor } from 'transcribee-ui-common/editor/transcription_editor';
import { downloadDataAsFile } from '../components/download_data_as_file';
import {
  updateDocument,
  useGetDocument,
  useGetDocumentMediaFiles,
  useGetDocumentTasks,
} from '../api/document';
import { TbFileExport, TbShare3 } from 'react-icons/tb';
import { Suspense, lazy, useState, useCallback, ComponentProps, useEffect } from 'react';
import { useDebugMode } from 'transcribee-ui-common/utils/debug_mode';
import { useAutomergeWebsocketEditor } from '../components/automerge_websocket_editor';
import { showModal } from 'transcribee-ui-common/components/modal';
import { Input } from 'transcribee-ui-common/components/form';
import { BiPencil } from 'react-icons/bi';
import { SubmitHandler, useForm } from 'react-hook-form';
import { Helmet } from 'react-helmet';
import { ShareModal } from '../components/share';
import { getDocumentWsUrl, useAuthData } from '../api/auth';
import { ExportModal } from 'transcribee-ui-common/editor/export/index';
import { PlayerBar } from 'transcribee-ui-common/editor/player';
import { minutesInMs } from 'transcribee-ui-common/utils/duration_in_ms';
import { Editor } from 'slate';
import { useEvent } from 'transcribee-ui-common/utils/use_event';
import { getRelativeTimeString } from 'transcribee-ui-common/utils/display_relative_time';
import {
  DocumentNotFinishedBanner,
  TranscriptionProgressIndicator,
} from 'transcribee-ui-common/components/transcription_progress';
import { SpeakerColorsProvider } from 'transcribee-ui-common/editor/speaker_colors';
import { Footer } from '../components/footer';
import { DocumentBottomSpacer } from 'transcribee-ui-common/components/document_bottom_spacer';
import { MediaPlayer } from 'transcribee-ui-common/utils/media_player';
import { useMediaPlayer } from 'transcribee-ui-common/utils/use_media_player';

const LazyDebugPanel = lazy(() =>
  import('transcribee-ui-common/editor/debug_panel').then((module) => ({
    default: module.DebugPanel,
  })),
);

type DocumentTitleInputs = {
  title: string;
};

function DocumentTitle({ name, onChange }: { name: string; onChange: (newTitle: string) => void }) {
  const [editable, setEditable] = useState(false);

  const {
    register,
    handleSubmit,
    formState: { errors },
  } = useForm<DocumentTitleInputs>();

  const onSubmit: SubmitHandler<DocumentTitleInputs> = (data) => {
    setEditable(false);
    onChange(data.title);
  };

  const cancelEdit = useCallback(
    (e: React.KeyboardEvent<HTMLInputElement> | React.MouseEvent<HTMLButtonElement>) => {
      if ('key' in e) {
        if (e.key === 'Escape') {
          setEditable(false);
        }
      } else {
        setEditable(false);
      }
    },
    [],
  );

  const startEdit = useCallback(() => setEditable(true), []);

  if (name == null || name == undefined) {
    return <></>;
  }

  if (editable) {
    return (
      <form onSubmit={handleSubmit(onSubmit)}>
        <div className="flex flex-row space-x-2">
          <Input
            autoFocus
            defaultValue={name}
            className="py-0 px-4 text-xl font-bold min-w-0 !mt-0"
            onKeyDown={cancelEdit}
            {...register('title', {
              validate: {
                notWhitespace: (v) => v.trim().length > 0,
              },
            })}
          />
          <SecondaryButton type="button" onClick={cancelEdit} className="py-0">
            Cancel
          </SecondaryButton>
          <PrimaryButton type="submit" className="py-0">
            Save
          </PrimaryButton>
        </div>
        {errors.title && (
          <p className="text-red-600 text-sm mt-1">{'Title must not be only whitespace'}</p>
        )}
      </form>
    );
  } else {
    return (
      <IconButton
        icon={BiPencil}
        label="edit document title"
        onClick={startEdit}
        iconAfter={true}
        className="rounded-xl px-4 py-1 flex min-w-0"
      >
        <TopBarTitle className="mr-3 inline-block">{name}</TopBarTitle>
      </IconButton>
    );
  }
}

export function DocumentPage({
  params: { documentId },
}: RouteComponentProps<{ documentId: string }>) {
  const { data, mutate } = useGetDocument({ document_id: documentId });
  const [_location, navigate] = useLocation();
  const debugMode = useDebugMode();
  const { isLoggedIn } = useAuthData();
  const mediaPlayer = useMediaPlayer();

  const url = getDocumentWsUrl(documentId);

  const [editor, initialValue, isConnected, lastSentTime] = useAutomergeWebsocketEditor(url, {
    onInitialSyncComplete: () => {
      if (!editor) return;

      const isNewDocument =
        editor.doc.version === undefined &&
        editor.doc.children === undefined &&
        editor.doc.speaker_names === undefined;
      if (!isNewDocument && editor.doc.version !== 2) {
        alert('The document is in an unsupported version.');
        navigate('/');
      }
    },
  });

  // prevent ctrl+s
  useEvent('keydown', (e: KeyboardEvent) => {
    const ctrlOrCmd = window.navigator.platform.match('Mac') ? e.metaKey : e.ctrlKey;
    if (ctrlOrCmd && e.key === 's') {
      e.preventDefault();
      console.log('CommandOrControl + S prevented – we automatically save the document anyways');
    }
  });

  return (
    <div className="h-screen flex flex-col">
      <Helmet>
        <title>{data?.name}</title>
      </Helmet>
      <div className="max-w-screen-xl w-full p-6 pb-0 -mb-6 mx-auto">
        <TopBar className="z-40">
          <TopBarPart
            className={
              isLoggedIn ? 'sticky left-4 -ml-12 mr-10 !items-start grow basis-0 min-w-0' : ''
            }
          >
            {isLoggedIn && (
              <IconButton
                icon={IoIosArrowBack}
                label="back to document gallery"
                onClick={() => navigate('/')}
              />
            )}
            {data?.has_full_access ? (
              <DocumentTitle
                name={data?.name}
                onChange={(newTitle: string) => {
                  mutate({ ...data, name: newTitle }, { revalidate: false });
                  updateDocument({ document_id: documentId, name: newTitle })
                    .catch((e) => {
                      console.error(e);
                      mutate(data);
                    }) // reset to old name
                    .then(() => mutate());
                }}
              />
            ) : (
              <TopBarTitle className="inline-block">{data?.name}</TopBarTitle>
            )}
          </TopBarPart>
          <SaveIndicator isConnected={isConnected} lastSentTime={lastSentTime} />
          <TopBarPart>
            {data?.has_full_access && (
              <IconButton
                icon={TbShare3}
                label={'share...'}
                onClick={() => {
                  showModal(<ShareModal documentId={documentId} onClose={() => showModal(null)} />);
                }}
              />
            )}
            {editor && (
              <IconButton
                icon={TbFileExport}
                label={'export...'}
                onClick={() => {
                  showModal(
                    <ExportModal
                      editor={editor}
                      onClose={() => showModal(null)}
                      document={data}
                      downloadFn={downloadDataAsFile}
                    />,
                  );
                }}
              />
            )}
            <TranscriptionProgressIndicatorAutoRefresh documentId={documentId} />
            {isLoggedIn && <MeButton />}
          </TopBarPart>
        </TopBar>
      </div>

      <SpeakerColorsProvider editor={editor}>
        <div className="overflow-y-scroll overscroll-contain h-screen flex">
          <div className="max-w-screen-xl p-6 mx-auto flex flex-col grow">
            <DocumentNotFinishedBannerAutoRefresh documentId={documentId} className="mt-6" />
            <TranscriptionEditor
              editor={editor}
              initialValue={initialValue}
              className={'grow flex flex-col'}
              readOnly={!data || !data.can_write}
            />
            <Footer className="mt-16" />
            {/* Spacer to prevent video preview from hiding text */}
            <DocumentBottomSpacer mediaPlayer={mediaPlayer} />
          </div>
        </div>
        <PlayerBarAutoMediaFiles
          documentId={documentId}
          editor={editor}
          mediaPlayer={mediaPlayer}
        />
      </SpeakerColorsProvider>

      {editor && debugMode && <Suspense>{<LazyDebugPanel editor={editor} />}</Suspense>}
    </div>
  );
}

export function DocumentNotFinishedBannerAutoRefresh({
  documentId,
  ...props
}: { documentId: string } & Partial<ComponentProps<typeof DocumentNotFinishedBanner>>) {
  const { data } = useGetDocumentTasks({ document_id: documentId }, { refreshInterval: 1 });
  if (data) {
    return <DocumentNotFinishedBanner {...props} tasks={data} />;
  }
}

export function TranscriptionProgressIndicatorAutoRefresh({ documentId }: { documentId: string }) {
  const { data } = useGetDocumentTasks({ document_id: documentId }, { refreshInterval: 1 });
  if (data) {
    return <TranscriptionProgressIndicator tasks={data} />;
  }
}

function PlayerBarAutoMediaFiles({
  documentId,
  editor,
  mediaPlayer,
}: {
  documentId: string;
  editor?: Editor;
  mediaPlayer: MediaPlayer;
}) {
  const { data: mediaFiles } = useGetDocumentMediaFiles(
    { document_id: documentId },
    {
      revalidateOnFocus: false,
      refreshInterval: minutesInMs(50), // media token expires after 1 hour
    },
  );

  if (editor && mediaFiles) {
    return (
      <PlayerBar
        mediaPlayer={mediaPlayer}
        documentId={documentId}
        editor={editor}
        mediaFiles={mediaFiles}
      />
    );
  }
}

function SaveIndicator({
  isConnected,
  lastSentTime,
}: {
  isConnected: boolean;
  lastSentTime: Date;
}) {
  const [currentTime, setCurrentTime] = useState(new Date());

  useEffect(() => {
    const interval = setInterval(() => setCurrentTime(new Date()), 100);
    return () => clearInterval(interval);
  }, []);

  return isConnected ? (
    <TopBarPart className="mx-8 text-sm text-gray-500 dark:text-gray-400">
      all edits saved
    </TopBarPart>
  ) : (
    <TopBarPart className="mx-8 text-sm text-red-700 dark:text-red-400 tabular-nums">
      disconnected (saved edit from {getRelativeTimeString(currentTime, lastSentTime)})
    </TopBarPart>
  );
}
