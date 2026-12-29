<script setup lang="ts">
import { useI18n } from '@vasakgroup/tauri-plugin-i18n';
import {
	ActionButton,
	AlertMessage,
	Checkbox,
	ConfigSection,
	FormGroup,
	PageHeader,
	PasswordField,
	SettingRow,
	Slider,
	TextInput,
} from '@vasakgroup/vue-libvasak';
import { computed, onMounted, ref } from 'vue';
import {
	finishLastfmAuthorization,
	getLastfmStatus,
	type LastfmStatus,
	setLastfmScrobbleRemote,
	startLastfmAuthorization,
	unlinkLastfm,
} from '@/services/lastfm.service';
import {
	connectSubsonic,
	disconnectSubsonic,
	getSubsonicStatus,
	type ServerInfo,
	type SubsonicStatus,
} from '@/services/subsonic.service';
import { MAX_CROSSFADE_SECONDS, MIN_CROSSFADE_SECONDS, useSettingsStore } from '@/stores/settings';
import { lastfmStep } from '@/tools/lastfm';

const { t } = useI18n();
const settings = useSettingsStore();

const lastfm = ref<LastfmStatus>({ configured: false, user: null, scrobbleRemote: false });
const pendingToken = ref<string | null>(null);
const lastfmError = ref<string | null>(null);

/**
 * Si hay una operación de Last.fm en curso.
 *
 * Sin esto, dos clics seguidos en «Vincular» son dos pedidos y dos pestañas del
 * navegador, y el token que vuelve segundo pisa al primero: la persona autoriza
 * uno y se confirma el otro, que nadie autorizó. Se pone antes del primer
 * `await`, así el segundo clic del mismo tic ya lo ve puesto.
 */
const lastfmBusy = ref(false);

const step = computed(() => lastfmStep(lastfm.value, pendingToken.value));

const linkedAs = computed(() =>
	t('settings.lastfmLinkedAs').replace('{0}', lastfm.value.user ?? '')
);

const server = ref<SubsonicStatus>({ configured: false, url: '', username: '' });
const serverUrl = ref('');
const serverUser = ref('');
// La contraseña sólo vive en este campo hasta que se manda: se vacía al
// terminar, salga bien o mal, y nunca se vuelve a mostrar.
const serverPassword = ref('');
const serverInfo = ref<ServerInfo | null>(null);
const serverError = ref<string | null>(null);
const serverBusy = ref(false);

const serverCanConnect = computed(
	() =>
		serverUrl.value.trim() !== '' && serverUser.value.trim() !== '' && serverPassword.value !== ''
);

const serverConnectedTo = computed(() =>
	t('settings.serverConnectedTo')
		.replace('{0}', server.value.url)
		.replace('{1}', server.value.username)
);

const serverInfoText = computed(() => {
	const info = serverInfo.value;
	if (!info) {
		return null;
	}
	if (!info.type && !info.serverVersion) {
		return t('settings.serverConnectedUnknown');
	}
	return t('settings.serverConnectedInfo')
		.replace('{0}', info.type || '?')
		.replace('{1}', info.serverVersion || '?');
});

onMounted(() => {
	void settings.load();
	void reloadLastfm();
	void reloadServer();
});

async function reloadServer() {
	try {
		// Sin respuesta se queda el estado «sin configurar», que es el de partida.
		server.value = (await getSubsonicStatus()) ?? server.value;
	} catch (error) {
		serverError.value = String(error);
	}
}

async function onServerConnect() {
	if (serverBusy.value || !serverCanConnect.value) {
		return;
	}

	serverBusy.value = true;
	serverError.value = null;
	try {
		serverInfo.value = await connectSubsonic(
			serverUrl.value.trim(),
			serverUser.value.trim(),
			serverPassword.value
		);
		await reloadServer();
		// Conectar un servidor apaga en el backend el consentimiento de scrobbling
		// remoto: hay que volver a prenderlo después de conectar (#119). Lo
		// reflejamos en la casilla preservando la cuenta vinculada, sin recargar
		// todo el estado de Last.fm.
		lastfm.value = { ...lastfm.value, scrobbleRemote: false };
	} catch (error) {
		serverInfo.value = null;
		serverError.value = String(error);
	} finally {
		serverPassword.value = '';
		serverBusy.value = false;
	}
}

async function onServerDisconnect() {
	if (serverBusy.value) {
		return;
	}

	serverBusy.value = true;
	serverError.value = null;
	try {
		server.value = await disconnectSubsonic();
		serverInfo.value = null;
		// Desconectar el servidor apaga en el backend el consentimiento de
		// scrobbling remoto (sigue a la conexión, #119). Lo reflejamos localmente
		// —preservando la cuenta vinculada— en vez de recargar todo el estado de
		// Last.fm: si esa lectura fallara devolvería OFF y escondería la cuenta
		// junto con el error, aunque desconectar Subsonic no desvincula Last.fm.
		lastfm.value = { ...lastfm.value, scrobbleRemote: false };
	} catch (error) {
		serverError.value = String(error);
	} finally {
		serverBusy.value = false;
	}
}

async function reloadLastfm() {
	lastfm.value = await getLastfmStatus();
}

async function onLink() {
	if (lastfmBusy.value) {
		return;
	}

	lastfmBusy.value = true;
	lastfmError.value = null;
	try {
		pendingToken.value = await startLastfmAuthorization();
	} catch (error) {
		lastfmError.value = String(error);
	} finally {
		lastfmBusy.value = false;
	}
}

async function onConfirm() {
	const token = pendingToken.value;
	if (!token || lastfmBusy.value) {
		return;
	}

	lastfmBusy.value = true;
	lastfmError.value = null;
	try {
		lastfm.value = await finishLastfmAuthorization(token);
		// Sólo al salir bien: si la persona todavía no autorizó allá, esto falla
		// y tiene que poder volver a apretar sin empezar la vuelta de nuevo.
		pendingToken.value = null;
	} catch (error) {
		lastfmError.value = String(error);
	} finally {
		lastfmBusy.value = false;
	}
}

function onCancel() {
	pendingToken.value = null;
	lastfmError.value = null;
}

async function onUnlink() {
	if (lastfmBusy.value) {
		return;
	}

	lastfmBusy.value = true;
	lastfmError.value = null;
	try {
		lastfm.value = await unlinkLastfm();
	} catch (error) {
		lastfmError.value = String(error);
	} finally {
		lastfmBusy.value = false;
	}
}

/**
 * Prende o apaga el scrobbling de un servidor de música.
 *
 * Comparte `lastfmBusy` con el resto de las acciones de Last.fm: sin eso, dos
 * cambios seguidos son dos pedidos y la respuesta que vuelve segunda pisa a la
 * primera —o restaura los controles de la cuenta después de que desvincular ya
 * salió bien—. Si la escritura falla, revertimos sólo la casilla a donde estaba
 * (el `v-model` la sigue) sin tocar el resto del estado: no recargamos todo
 * porque, si esa segunda lectura también fallara, devolvería `OFF` y escondería
 * la cuenta vinculada junto con el error.
 */
async function onToggleScrobbleRemote(enabled: boolean) {
	if (lastfmBusy.value) {
		return;
	}

	lastfmBusy.value = true;
	lastfmError.value = null;
	try {
		lastfm.value = await setLastfmScrobbleRemote(enabled);
	} catch (error) {
		lastfmError.value = String(error);
		lastfm.value = { ...lastfm.value, scrobbleRemote: !enabled };
	} finally {
		lastfmBusy.value = false;
	}
}

const secondsLabel = computed(() =>
	t(settings.crossfadeSeconds === 1 ? 'settings.secondsOne' : 'settings.secondsOther').replace(
		'{0}',
		String(settings.crossfadeSeconds)
	)
);

const onToggle = (checked: boolean) => {
	void settings.setCrossfadeEnabled(checked);
};

// Se guarda al soltar (`lazy`), no en cada paso del arrastre: cada valor es una
// escritura en disco y un aviso al hilo de audio.
const onSeconds = (seconds: number) => {
	void settings.setCrossfadeSeconds(seconds);
};
</script>

<template>
	<div class="flex h-full flex-col gap-4 overflow-y-auto px-4 py-4">
		<PageHeader :eyebrow="t('settings.eyebrow')" :title="t('settings.title')" size="lg" />

		<section :aria-label="t('settings.playbackGroup')">
		<ConfigSection :title="t('settings.playbackGroup')" as="h2" class="gap-4">
			<!-- Una casilla, como antes: el encadenado se prende o se apaga. -->
			<SettingRow :label="t('settings.crossfade')" :description="t('settings.crossfadeHint')" control-id="crossfade-enabled">
				<Checkbox
					id="crossfade-enabled"
					:model-value="settings.crossfadeEnabled"
					:label="t('settings.crossfade')"
					hide-label
					@change="onToggle"
				/>
			</SettingRow>

			<!-- The slider is disabled rather than hidden: someone who turns the
			     overlap off should still see the length it will come back with. -->
			<div class="grid gap-1.5" :class="settings.crossfadeEnabled ? '' : 'opacity-50'">
				<span class="flex items-baseline justify-between gap-2">
					<span class="text-xs uppercase tracking-[0.14em] text-tx-muted">
						{{ t('settings.crossfadeLength') }}
					</span>
					<span class="text-sm font-medium text-tx-main">{{ secondsLabel }}</span>
				</span>
				<Slider
					:model-value="settings.crossfadeSeconds"
					:min="MIN_CROSSFADE_SECONDS"
					:max="MAX_CROSSFADE_SECONDS"
					:step="1"
					:label="t('settings.crossfadeLength')"
					:value-text="secondsLabel"
					:disabled="!settings.crossfadeEnabled"
					lazy
					@change="onSeconds"
				/>
			</div>

			<p class="text-xs text-tx-muted">{{ t('settings.crossfadeSegueWarning') }}</p>

			<template #actions>
				<ActionButton :label="t('settings.restoreDefaults')" variant="secondary" size="sm" @click="settings.resetCrossfade()" />
			</template>
		</ConfigSection>
		</section>

		<!-- Sin clave de API no se dibuja nada: es el caso de casi todo el mundo,
		     y una sección que promete vincular algo que no se puede vincular es
		     peor que no tenerla. Igual que la presencia en Discord. -->
		<section v-if="step !== 'hidden'" :aria-label="t('settings.lastfmGroup')">
		<ConfigSection :title="t('settings.lastfmGroup')" :description="t('settings.lastfmHint')" as="h2" class="gap-3">
			<template v-if="step === 'linked'">
				<div class="flex min-w-0 flex-wrap items-center justify-between gap-4">
					<span class="min-w-0 break-words text-sm text-tx-main">{{ linkedAs }}</span>
					<ActionButton
						:label="t('settings.lastfmUnlink')"
						variant="secondary"
						size="sm"
						:disabled="lastfmBusy"
						@click="onUnlink"
					/>
				</div>

				<!-- Las escuchas locales se publican siempre; esto decide sólo las
				     de un servidor de música, que vienen apagadas. -->
				<SettingRow
					:label="t('settings.lastfmScrobbleRemote')"
					:description="t('settings.lastfmScrobbleRemoteHint')"
					control-id="lastfm-scrobble-remote"
				>
					<!-- `v-model`, no sólo `:model-value`: la casilla de vue-libvasak
					     mueve su modelo interno al tocarla, y sin un oyente de
					     `update:modelValue` recargar el valor sin cambios tras un
					     error no la vuelve a su lugar. Con `v-model` la recarga del
					     estado sí la restaura. -->
					<Checkbox
						id="lastfm-scrobble-remote"
						v-model="lastfm.scrobbleRemote"
						:label="t('settings.lastfmScrobbleRemote')"
						hide-label
						:disabled="lastfmBusy"
						@change="onToggleScrobbleRemote"
					/>
				</SettingRow>
			</template>

			<div v-else-if="step === 'authorizing'" class="grid gap-2">
				<p class="text-sm text-tx-main">{{ t('settings.lastfmAuthorizing') }}</p>
				<div class="flex flex-wrap justify-end gap-2">
					<ActionButton :label="t('settings.lastfmCancel')" variant="secondary" size="sm" @click="onCancel" />
					<ActionButton :label="t('settings.lastfmConfirm')" size="sm" :disabled="lastfmBusy" @click="onConfirm" />
				</div>
			</div>

			<div v-else class="flex justify-end">
				<ActionButton :label="t('settings.lastfmLink')" size="sm" :disabled="lastfmBusy" @click="onLink" />
			</div>

			<AlertMessage v-if="lastfmError" tone="error" icon="auto">
				{{ t('settings.lastfmError').replace('{0}', lastfmError) }}
			</AlertMessage>
		</ConfigSection>
		</section>

		<section :aria-label="t('settings.serverGroup')">
		<ConfigSection :title="t('settings.serverGroup')" :description="t('settings.serverHint')" as="h2" class="gap-3">
			<div v-if="server.configured" class="flex min-w-0 flex-wrap items-center justify-between gap-4">
				<div class="min-w-0">
					<span class="block min-w-0 break-words text-sm text-tx-main">{{ serverConnectedTo }}</span>
					<span v-if="serverInfoText" class="block text-xs text-tx-muted">{{ serverInfoText }}</span>
				</div>
				<ActionButton
					:label="t('settings.serverDisconnect')"
					variant="secondary"
					size="sm"
					:disabled="serverBusy"
					@click="onServerDisconnect"
				/>
			</div>

			<form v-else class="grid gap-3" @submit.prevent="onServerConnect">
				<FormGroup :label="t('settings.serverUrl')" variant="eyebrow">
					<template #default="{ id, describedBy, invalid }">
						<TextInput
							:id="id"
							v-model="serverUrl"
							type="url"
							autocomplete="off"
							:spellcheck="false"
							:placeholder="t('settings.serverUrlPlaceholder')"
							:described-by="describedBy"
							:invalid="invalid"
							:disabled="serverBusy"
						/>
					</template>
				</FormGroup>
				<FormGroup :label="t('settings.serverUsername')" variant="eyebrow">
					<template #default="{ id }">
						<TextInput
							:id="id"
							v-model="serverUser"
							v-bind="{ autocomplete: 'username' }"
							:spellcheck="false"
							:disabled="serverBusy"
						/>
					</template>
				</FormGroup>
				<FormGroup :label="t('settings.serverPassword')" variant="eyebrow">
					<template #default="{ id }">
						<PasswordField
							:id="id"
							v-model="serverPassword"
							v-bind="{ autocomplete: 'current-password' }"
							:disabled="serverBusy"
						/>
					</template>
				</FormGroup>
				<div class="flex justify-end">
					<ActionButton
						:label="serverBusy ? t('settings.serverConnecting') : t('settings.serverConnect')"
						size="sm"
						:loading="serverBusy"
						:disabled="serverBusy || !serverCanConnect"
						@click="onServerConnect"
					/>
				</div>
			</form>

			<AlertMessage v-if="serverError" tone="error" icon="auto">
				{{ t('settings.serverError').replace('{0}', serverError) }}
			</AlertMessage>
		</ConfigSection>
		</section>
	</div>
</template>
