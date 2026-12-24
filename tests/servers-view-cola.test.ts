import { afterEach, beforeEach, describe, expect, jest, test } from 'bun:test';
import { flushPromises, mount, type VueWrapper } from '@vue/test-utils';
import { createPinia, setActivePinia } from 'pinia';
import { defineComponent } from 'vue';
import { routerKey } from 'vue-router';
import ServersView from '@/components/views/ServersView.vue';
import type { RemoteSong } from '@/services/subsonic.service';
import { usePlayerStore } from '@/stores/player';
import { contestar, olvidarTodo } from './dobles';

/**
 * Tocar una pista de la vista de servidores la reproduce **y deja las
 * siguientes de la misma lista en la cola**, para que avance sola.
 *
 * El scroller virtual no mide nada en `happy-dom`, así que se reemplaza por uno
 * que dibuja todas las filas.
 */

const cancion = (id: string): RemoteSong => ({
	id,
	title: `Título ${id}`,
	artist: 'Artista',
	album: 'Álbum',
	album_artist: 'Artista',
	track_no: Number(id.slice(1)),
	duration: 100,
});

const album = { id: 'al1', name: 'Disco', artist: 'Artista', song_count: 3, duration: 300 };
const canciones = [cancion('s1'), cancion('s2'), cancion('s3')];

const ScrollerPlano = defineComponent({
	props: { items: { type: Array, default: () => [] } },
	template: '<div><div v-for="item in items" :key="item.key"><slot :item="item" /></div></div>',
});

let vista: VueWrapper | null = null;
let reproducidas: string[][] = [];

async function montar() {
	const player = usePlayerStore();
	reproducidas = [];
	player.playRemoteList = async (songs: RemoteSong[]) => {
		reproducidas.push(songs.map((song) => song.id));
	};
	vista = mount(ServersView, {
		global: {
			components: { RecycleScroller: ScrollerPlano },
			stubs: { RecycleScroller: ScrollerPlano },
			provide: { [routerKey as unknown as symbol]: { push: () => {} } },
		},
	});
	await flushPromises();
	return vista;
}

/** Los botones de pista: los que llevan el título, no el de play ni el álbum. */
const botonDePista = (v: VueWrapper, titulo: string) => {
	const boton = v.findAll('li button').find((candidato) => candidato.text().includes(titulo));
	if (!boton) {
		throw new Error(`no hay una fila con ${titulo}`);
	}
	return boton;
};

beforeEach(() => {
	setActivePinia(createPinia());
	contestar('subsonic_status', { configured: true, url: 'http://nas', username: 'ana' });
	contestar('subsonic_get_albums', [album]);
	contestar('subsonic_get_album', { album, songs: canciones });
});

afterEach(() => {
	vista?.unmount();
	vista = null;
	jest.useRealTimers();
	olvidarTodo();
});

describe('reproducir desde la vista de servidores', () => {
	test('tocar una pista del medio de un álbum encola esa y las siguientes', async () => {
		const v = await montar();
		await v.get('button.cursor-pointer.h-\\[80px\\]').trigger('click');
		await flushPromises();

		await botonDePista(v, 'Título s2').trigger('click');
		await flushPromises();

		expect(reproducidas).toEqual([['s2', 's3']]);
	});

	test('tocar la primera de un álbum encola todo el álbum', async () => {
		const v = await montar();
		await v.get('button.cursor-pointer.h-\\[80px\\]').trigger('click');
		await flushPromises();

		await botonDePista(v, 'Título s1').trigger('click');
		await flushPromises();

		expect(reproducidas).toEqual([['s1', 's2', 's3']]);
	});

	test('en los resultados de búsqueda también encola desde la elegida', async () => {
		jest.useFakeTimers();
		contestar('subsonic_search', { albums: [], songs: canciones });
		const v = await montar();

		await v.get('input').setValue('tit');
		jest.advanceTimersByTime(300);
		jest.useRealTimers();
		await flushPromises();

		await botonDePista(v, 'Título s2').trigger('click');
		await flushPromises();

		expect(reproducidas).toEqual([['s2', 's3']]);
	});
});
