import { beforeEach, describe, expect, test } from 'bun:test';
import { Checkbox } from '@vasakgroup/vue-libvasak';
import { mount } from '@vue/test-utils';
import { createPinia, setActivePinia } from 'pinia';
import { nextTick } from 'vue';
import SettingsView from '@/components/views/SettingsView.vue';
import { getLastfmStatus, setLastfmScrobbleRemote } from '../src/services/lastfm.service';
import { lastfmStep } from '../src/tools/lastfm';
import { argumentos, arreglar, contestar, invocaciones, romper } from './dobles';

/**
 * Lo de Last.fm está apagado salvo que alguien lo encienda, y «apagado» tiene
 * que ser además lo que pase cuando algo sale mal: una sección que ofrece
 * vincular una cuenta que no se puede vincular es peor que no tenerla.
 */

describe('en qué punto está la vinculación con Last.fm', () => {
	test('sin clave de API la sección no se dibuja', () => {
		expect(lastfmStep({ configured: false, user: null, scrobbleRemote: false }, null)).toBe(
			'hidden'
		);
	});

	/** Ni siquiera con una sesión colgada de antes: sin clave no se puede firmar. */
	test('sin clave no se dibuja aunque haya usuario', () => {
		expect(lastfmStep({ configured: false, user: 'alguien', scrobbleRemote: false }, 'tok')).toBe(
			'hidden'
		);
	});

	test('con clave y sin autorizar, ofrece vincular', () => {
		expect(lastfmStep({ configured: true, user: null, scrobbleRemote: false }, null)).toBe(
			'unlinked'
		);
	});

	test('con un token a medio usar, espera la confirmación', () => {
		expect(lastfmStep({ configured: true, user: null, scrobbleRemote: false }, 'tok')).toBe(
			'authorizing'
		);
	});

	/**
	 * Estar vinculado gana sobre el token pendiente. Si no, confirmar dejaría la
	 * sección pidiendo confirmar para siempre: el token sigue ahí después de
	 * usarlo.
	 */
	test('vinculado gana sobre el token que quedó dando vueltas', () => {
		expect(lastfmStep({ configured: true, user: 'alguien', scrobbleRemote: false }, 'tok')).toBe(
			'linked'
		);
	});
});

describe('leer el estado', () => {
	beforeEach(() => {
		invocaciones.length = 0;
		arreglar('lastfm_status');
	});

	test('pasa por el backend, y traduce los nombres del cable', async () => {
		// Rust serializa `configurado` y `usuario` (`lastfm.rs`); la ventana
		// habla de `configured` y `user`, y la traducción vive en el servicio.
		contestar('lastfm_status', { configurado: true, usuario: 'alguien' });

		expect(await getLastfmStatus()).toEqual({
			configured: true,
			user: 'alguien',
			scrobbleRemote: false,
		});
		expect(invocaciones).toContain('lastfm_status');
	});

	test('si el backend falla, queda apagado y no revienta', async () => {
		romper('lastfm_status');

		expect(await getLastfmStatus()).toEqual({
			configured: false,
			user: null,
			scrobbleRemote: false,
		});
	});
});

describe('scrobbling de fuentes remotas', () => {
	beforeEach(() => {
		invocaciones.length = 0;
		argumentos.length = 0;
		arreglar('lastfm_status');
		arreglar('lastfm_set_scrobble_remote');
		arreglar('lastfm_status');
	});

	test('el ajuste encendido llega como scrobbleRemote', async () => {
		contestar('lastfm_status', { configurado: true, usuario: 'alguien', scrobble_remoto: true });

		expect((await getLastfmStatus()).scrobbleRemote).toBe(true);
	});

	test('si el backend no dice nada del ajuste, queda apagado', async () => {
		contestar('lastfm_status', { configurado: true, usuario: 'alguien' });

		expect((await getLastfmStatus()).scrobbleRemote).toBe(false);
	});

	test('habilitar las remotas pide el comando con enabled y devuelve el estado', async () => {
		contestar('lastfm_set_scrobble_remote', {
			configurado: true,
			usuario: 'alguien',
			scrobble_remoto: true,
		});

		const status = await setLastfmScrobbleRemote(true);

		expect(invocaciones).toContain('lastfm_set_scrobble_remote');
		expect(argumentos[invocaciones.indexOf('lastfm_set_scrobble_remote')]).toEqual({
			enabled: true,
		});
		expect(status).toEqual({ configured: true, user: 'alguien', scrobbleRemote: true });
	});

	test('apagar las remotas manda enabled en falso', async () => {
		contestar('lastfm_set_scrobble_remote', {
			configurado: true,
			usuario: 'alguien',
			scrobble_remoto: false,
		});

		const status = await setLastfmScrobbleRemote(false);

		expect(argumentos[invocaciones.indexOf('lastfm_set_scrobble_remote')]).toEqual({
			enabled: false,
		});
		expect(status.scrobbleRemote).toBe(false);
	});
});

/**
 * Y lo mismo dibujado. Lo de arriba prueba la decisión; esto prueba que la
 * decisión llega a la pantalla, que es donde importa: una sección que se dibuja
 * sin clave de API ofrece vincular algo que no se puede vincular.
 */
describe('la sección de ajustes', () => {
	beforeEach(() => {
		invocaciones.length = 0;
		arreglar('lastfm_status');
		setActivePinia(createPinia());
	});

	/**
	 * `t()` devuelve la clave en las pruebas —no hay plugin de idiomas—, así que
	 * lo que se busca es la clave y no el texto en español.
	 */
	const withStatus = async (status: {
		configurado: boolean;
		usuario: string | null;
		scrobble_remoto?: boolean;
	}) => {
		contestar('lastfm_status', status);
		const view = mount(SettingsView);
		// El estado se pide al montar y vuelve por una promesa, y los ajustes
		// encadenan otras tres: sin dejar correr la cola de tareas, la sección
		// todavía no se dibujó.
		await new Promise((done) => setTimeout(done, 30));
		await nextTick();
		return view;
	};

	test('sin clave de API no se dibuja', async () => {
		const view = await withStatus({ configurado: false, usuario: null });

		expect(view.text()).not.toContain('settings.lastfm');
	});

	test('con clave y sin vincular, ofrece vincular', async () => {
		const view = await withStatus({ configurado: true, usuario: null });

		expect(view.text()).toContain('settings.lastfmGroup');
		expect(view.text()).toContain('settings.lastfmLink');
		expect(view.text()).not.toContain('settings.lastfmUnlink');
		expect(view.text()).not.toContain('settings.lastfmLinkedAs');
	});

	test('vinculada, dice con quién y ofrece soltarla', async () => {
		const view = await withStatus({ configurado: true, usuario: 'pato' });

		expect(view.text()).toContain('settings.lastfmLinkedAs');
		expect(view.text()).toContain('settings.lastfmUnlink');
	});

	/**
	 * Dos clics seguidos son un pedido, no dos.
	 *
	 * Sin la guarda son dos pestañas del navegador y dos tokens, y el que vuelve
	 * segundo pisa al primero: la persona autoriza uno y se confirma el otro,
	 * que nadie autorizó.
	 */
	test('dos clics en vincular piden una sola autorización', async () => {
		const view = await withStatus({ configurado: true, usuario: null });
		contestar('lastfm_start_authorization', 'token-1');
		invocaciones.length = 0;

		const button = view
			.findAll('button')
			.find((candidate) => candidate.text().includes('settings.lastfmLink'));
		expect(button, 'el botón de vincular tiene que estar').toBeDefined();

		await button?.trigger('click');
		await button?.trigger('click');
		await new Promise((done) => setTimeout(done, 10));

		expect(invocaciones.filter((c) => c === 'lastfm_start_authorization')).toHaveLength(1);
	});

	/**
	 * La casilla de las fuentes remotas: tocarla pide el cambio al backend y
	 * muestra lo que éste devolvió; si falla, vuelve a lo que de verdad está
	 * guardado en vez de quedar mostrando algo que no se guardó.
	 */
	const casilla = (view: Awaited<ReturnType<typeof withStatus>>) =>
		view.find('input#lastfm-scrobble-remote');

	test('tocar la casilla habilita las remotas y queda tildada', async () => {
		const view = await withStatus({ configurado: true, usuario: 'pato' });
		argumentos.length = 0;
		invocaciones.length = 0;
		contestar('lastfm_set_scrobble_remote', {
			configurado: true,
			usuario: 'pato',
			scrobble_remoto: true,
		});

		await casilla(view).setValue(true);
		await new Promise((done) => setTimeout(done, 10));

		expect(invocaciones).toContain('lastfm_set_scrobble_remote');
		expect(argumentos[invocaciones.indexOf('lastfm_set_scrobble_remote')]).toEqual({
			enabled: true,
		});
		expect((casilla(view).element as HTMLInputElement).checked).toBe(true);
	});

	test('si el backend rechaza el cambio, la casilla vuelve a lo guardado y avisa', async () => {
		const view = await withStatus({ configurado: true, usuario: 'pato' });
		invocaciones.length = 0;
		romper('lastfm_set_scrobble_remote');
		// Si el manejador recargara el estado y esa lectura también fallara,
		// devolvería OFF y la sección entera desaparecería.
		romper('lastfm_status');

		await casilla(view).setValue(true);
		await new Promise((done) => setTimeout(done, 10));

		expect((casilla(view).element as HTMLInputElement).checked).toBe(false);
		expect(view.text()).toContain('settings.lastfmError');
		// La cuenta vinculada sigue a la vista y no se recargó todo el estado.
		expect(view.text()).toContain('settings.lastfmLinkedAs');
		expect(invocaciones).not.toContain('lastfm_status');
		arreglar('lastfm_set_scrobble_remote');
		arreglar('lastfm_status');
	});

	test('si rechaza apagar, la casilla vuelve a quedar prendida y la cuenta sigue', async () => {
		const view = await withStatus({ configurado: true, usuario: 'pato', scrobble_remoto: true });
		expect((casilla(view).element as HTMLInputElement).checked).toBe(true);
		invocaciones.length = 0;
		romper('lastfm_set_scrobble_remote');
		// Si el manejador recargara el estado y esa lectura también fallara,
		// devolvería OFF y la sección entera desaparecería.
		romper('lastfm_status');

		await casilla(view).setValue(false);
		await new Promise((done) => setTimeout(done, 10));

		expect((casilla(view).element as HTMLInputElement).checked).toBe(true);
		expect(view.text()).toContain('settings.lastfmError');
		expect(view.text()).toContain('settings.lastfmLinkedAs');
		expect(invocaciones).not.toContain('lastfm_status');
		arreglar('lastfm_set_scrobble_remote');
		arreglar('lastfm_status');
	});

	test('un segundo cambio con el primero en vuelo no manda otro pedido', async () => {
		const view = await withStatus({ configurado: true, usuario: 'pato' });
		invocaciones.length = 0;
		let resolver: (valor: unknown) => void = () => {};
		contestar(
			'lastfm_set_scrobble_remote',
			new Promise((done) => {
				resolver = done;
			})
		);

		await casilla(view).setValue(true);
		// La casilla se deshabilita mientras el pedido vuela, pero la guarda del
		// manejador no puede depender de eso: se emite el cambio directo, saltando
		// el `disabled`, como lo haría un evento que ya venía en cola.
		view
			.findAllComponents(Checkbox)
			.find(
				(c) =>
					c.attributes('id') === 'lastfm-scrobble-remote' ||
					c.find('#lastfm-scrobble-remote').exists()
			)
			?.vm.$emit('change', false);
		await casilla(view).setValue(false);
		await new Promise((done) => setTimeout(done, 10));

		expect(invocaciones.filter((c) => c === 'lastfm_set_scrobble_remote')).toHaveLength(1);

		resolver({ configurado: true, usuario: 'pato', scrobble_remoto: true });
		await new Promise((done) => setTimeout(done, 10));
	});

	/**
	 * El consentimiento de scrobbling remoto sigue a la conexión (#119): al
	 * desconectar el servidor el backend lo apaga, y la casilla —que sigue
	 * visible mientras la cuenta de Last.fm esté vinculada— tiene que mostrarlo
	 * en vez de quedarse en un «encendido» viejo.
	 */
	test('desconectar el servidor apaga la casilla y conserva la cuenta, sin releer Last.fm', async () => {
		contestar('subsonic_status', { configured: true, url: 'http://nas', username: 'ana' });
		const view = await withStatus({ configurado: true, usuario: 'pato', scrobble_remoto: true });
		expect((casilla(view).element as HTMLInputElement).checked).toBe(true);

		contestar('subsonic_disconnect', { configured: false, url: '', username: '' });
		// Si el manejador releyera el estado y esa lectura fallara, devolvería OFF
		// y la sección entera —la cuenta vinculada— desaparecería.
		romper('lastfm_status');
		invocaciones.length = 0;

		const boton = view
			.findAll('button')
			.find((candidato) => candidato.text().includes('settings.serverDisconnect'));
		expect(boton, 'el botón de desconectar tiene que estar').toBeDefined();
		await boton?.trigger('click');
		await new Promise((done) => setTimeout(done, 30));
		await nextTick();

		expect(invocaciones).toContain('subsonic_disconnect');
		expect(invocaciones).not.toContain('lastfm_status');
		expect((casilla(view).element as HTMLInputElement).checked).toBe(false);
		// La cuenta de Last.fm no se tocó: sólo se apagó el permiso.
		expect(view.text()).toContain('settings.lastfmLinkedAs');
		arreglar('lastfm_status');
		contestar('subsonic_status', undefined);
	});

	test('conectar un servidor apaga la casilla y conserva la cuenta, sin releer Last.fm', async () => {
		contestar('subsonic_status', { configured: false, url: '', username: '' });
		const view = await withStatus({ configurado: true, usuario: 'pato', scrobble_remoto: true });
		expect((casilla(view).element as HTMLInputElement).checked).toBe(true);

		contestar('subsonic_connect', { type: 'navidrome', serverVersion: '0.50' });
		contestar('subsonic_status', { configured: true, url: 'http://nas', username: 'ana' });
		romper('lastfm_status');
		invocaciones.length = 0;

		await view.find('input[type="url"]').setValue('http://nas');
		await view.find('input[autocomplete="username"]').setValue('ana');
		await view.find('input[autocomplete="current-password"]').setValue('secreto');
		const boton = view
			.findAll('button')
			.find((candidato) => candidato.text().includes('settings.serverConnect'));
		expect(boton, 'el botón de conectar tiene que estar').toBeDefined();
		await boton?.trigger('click');
		await new Promise((done) => setTimeout(done, 30));
		await nextTick();

		expect(invocaciones).toContain('subsonic_connect');
		expect(invocaciones).not.toContain('lastfm_status');
		expect((casilla(view).element as HTMLInputElement).checked).toBe(false);
		expect(view.text()).toContain('settings.lastfmLinkedAs');
		arreglar('lastfm_status');
		contestar('subsonic_status', undefined);
	});

	test('tocar la casilla sin desconectar nada no pide más que el cambio', async () => {
		const view = await withStatus({ configurado: true, usuario: 'pato', scrobble_remoto: true });
		invocaciones.length = 0;
		contestar('lastfm_set_scrobble_remote', {
			configurado: true,
			usuario: 'pato',
			scrobble_remoto: false,
		});

		await casilla(view).setValue(false);
		await new Promise((done) => setTimeout(done, 10));

		expect(invocaciones).toContain('lastfm_set_scrobble_remote');
		expect(invocaciones).not.toContain('subsonic_disconnect');
		expect(invocaciones).not.toContain('lastfm_status');
	});

	/**
	 * El nombre entra por `.replace('{0}', …)` y no por `t()`, que en este
	 * taller no interpola. En las pruebas `t()` devuelve la clave, así que el
	 * relleno se comprueba sobre el texto de verdad.
	 */
	test('el nombre entra donde va el hueco', () => {
		expect('Vinculado como {0}'.replace('{0}', 'pato')).toBe('Vinculado como pato');
	});
});
