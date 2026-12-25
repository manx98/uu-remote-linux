/* Run ONLY on a disposable Xvfb display. Tests transport with synthetic bytes. */
#include <X11/Xlib.h>
#include <X11/Xatom.h>
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
void *clipboard_open_mode(const char *,int);
int clipboard_set(void *,const unsigned char *,size_t);
int clipboard_set_image(void *,const unsigned char *,size_t);
int clipboard_poll_kind(void *,unsigned char *,size_t,int *);
void clipboard_close(void *);
#define SIZE (512*1024+17)
#define STEP (32*1024)
static void notify(Display *d,XSelectionRequestEvent *r,Atom property){
    XEvent e;memset(&e,0,sizeof(e));e.xselection=(XSelectionEvent){.type=SelectionNotify,.display=d,.requestor=r->requestor,.selection=r->selection,.target=r->target,.property=property,.time=r->time};
    XSendEvent(d,r->requestor,False,0,&e);XFlush(d);
}
int main(void){
    XInitThreads();Display *d=XOpenDisplay(NULL);assert(d);
    Window w=XCreateSimpleWindow(d,DefaultRootWindow(d),0,0,1,1,0,0,0);
    XSelectInput(d,w,PropertyChangeMask);
    Atom sel=XInternAtom(d,"CLIPBOARD",False),png=XInternAtom(d,"image/png",False),
      targets=XInternAtom(d,"TARGETS",False),incr=XInternAtom(d,"INCR",False),prop=XInternAtom(d,"TEST_CLIPBOARD_IMAGE",False),utf8=XInternAtom(d,"UTF8_STRING",False);
    unsigned char *source=malloc(SIZE),*buffer=malloc(SIZE),*received=malloc(SIZE);assert(source&&buffer&&received);
    for(size_t i=0;i<SIZE;i++)source[i]=(unsigned char)((i*47+13)^(i>>11));
    XSetSelectionOwner(d,sel,w,CurrentTime);XSync(d,False);
    void *bridge=clipboard_open_mode(NULL,1);assert(bridge);
    int kind=0;assert(clipboard_poll_kind(bridge,buffer,SIZE,&kind)==-2);
    usleep(5000);
    XSetSelectionOwner(d,sel,w,CurrentTime);XSync(d,False);
    Window req=0;Atom remote_prop=None;size_t sent=0;int result=-2;
    for(int i=0;i<3000&&result<0;i++){
        result=clipboard_poll_kind(bridge,buffer,SIZE,&kind);
        while(XPending(d)){
            XEvent e;XNextEvent(d,&e);
            if(e.type==SelectionRequest){
                XSelectionRequestEvent *r=&e.xselectionrequest;
                if(r->target==targets){
                    Atom a[]={targets,utf8,png};XChangeProperty(d,r->requestor,r->property,XA_ATOM,32,PropModeReplace,(unsigned char*)a,3);notify(d,r,r->property);
                }else{
                    assert(r->target==png);
                    req=r->requestor;remote_prop=r->property;sent=0;
                    XSelectInput(d,req,PropertyChangeMask);
                    unsigned long total=SIZE;XChangeProperty(d,req,remote_prop,incr,32,PropModeReplace,(unsigned char*)&total,1);notify(d,r,remote_prop);
                }
            }else if(e.type==PropertyNotify&&e.xproperty.window==req&&e.xproperty.atom==remote_prop&&e.xproperty.state==PropertyDelete){
                size_t n=SIZE-sent;if(n>STEP)n=STEP;
                XChangeProperty(d,req,remote_prop,png,8,PropModeReplace,source+sent,(int)n);XFlush(d);sent+=n;
                if(!n)req=0;
            }
        }
        usleep(1000);
    }
    assert(result==SIZE&&kind==2&&!memcmp(buffer,source,SIZE));
    /* Remote image owned by bridge; requesting app must receive INCR chunks. */
    assert(clipboard_set_image(bridge,source,SIZE)==0);
    XConvertSelection(d,sel,png,prop,w,CurrentTime);XFlush(d);
    int started=0,done=0;size_t got=0;
    for(int i=0;i<3000&&!done;i++){
        assert(clipboard_poll_kind(bridge,buffer,SIZE,&kind)==-2);
        while(XPending(d)){
            XEvent e;XNextEvent(d,&e);
            if(e.type==SelectionNotify&&e.xselection.target==png){
                assert(e.xselection.property==prop);
                Atom a;int f;unsigned long n,remain;unsigned char *v;
                assert(XGetWindowProperty(d,w,prop,0,1,True,AnyPropertyType,&a,&f,&n,&remain,&v)==Success);
                assert(a==incr&&f==32&&n==1&&*(unsigned long*)v==SIZE);XFree(v);XFlush(d);started=1;
            }else if(started&&e.type==PropertyNotify&&e.xproperty.window==w&&e.xproperty.atom==prop&&e.xproperty.state==PropertyNewValue){
                Atom a;int f;unsigned long n,remain;unsigned char *v;
                assert(XGetWindowProperty(d,w,prop,0,(SIZE+3)/4,True,AnyPropertyType,&a,&f,&n,&remain,&v)==Success);
                assert(a==png&&f==8&&!remain&&got+n<=SIZE);
                if(n){memcpy(received+got,v,n);got+=n;}else done=1;
                if(v)XFree(v);
                XFlush(d);
            }
        }
        usleep(1000);
    }
    assert(done&&got==SIZE&&!memcmp(received,source,SIZE));
    /* Switch image->text on same owner; old image no longer advertised. */
    const char text[]="image then text";
    assert(clipboard_set(bridge,(const unsigned char*)text,strlen(text))==0);
    XConvertSelection(d,sel,targets,prop,w,CurrentTime);XFlush(d);
    done=0;
    for(int i=0;i<300&&!done;i++){
        assert(clipboard_poll_kind(bridge,buffer,SIZE,&kind)==-2);
        while(XPending(d)){
            XEvent e;XNextEvent(d,&e);
            if(e.type!=SelectionNotify||e.xselection.target!=targets)continue;
            Atom a;int f;unsigned long n,remain;unsigned char *v;
            assert(XGetWindowProperty(d,w,prop,0,16,True,AnyPropertyType,&a,&f,&n,&remain,&v)==Success);
            assert(a==XA_ATOM&&f==32&&n==3&&!remain);
            for(unsigned long j=0;j<n;j++)assert(((Atom*)v)[j]!=png);
            XFree(v);done=1;
        }
        usleep(1000);
    }
    assert(done);
    clipboard_close(bridge);XDestroyWindow(d,w);XCloseDisplay(d);free(source);free(buffer);free(received);
    puts("PASS: PNG preference, 512KiB INCR both directions, no echo, image->text");
}
